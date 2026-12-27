// SPDX-License-Identifier: BSD-3-Clause-Clear
//! MT7921 firmware + air mock behind the `Mmio` / `DmaMem` traits (lane
//! `mtsim`, orch/designs/mt7921.md). The device side of everything the driver
//! does: the WFDMA ring consumer, the ROM (patch semaphore, download
//! accounting), the running firmware (MCU commands, scan, ROC, BSS / STA
//! state checks, keys), the "air" (APs) and fault injection.
//!
//! Register map, ring layout, descriptor format and MCU TXD/RXD layouts are
//! translated from Linux's drivers/net/wireless/mediatek/mt76/
//! {dma.h,mt792x_regs.h,mt7921/regs.h,mt7921/pci.c,mt792x_dma.c,mt792x_core.c,
//! mt76_connac_mcu.{h,c},mt76_connac2_mac.h,mt7921/mac.c}.
//!
//! Copyright (C) MediaTek Inc., Lorenzo Bianconi. Licensed under the Clear BSD
//! License (BSD-3-Clause-Clear): the full notice, conditions and disclaimer
//! are in drivers/src/mt76/LICENSE.mt76 and apply to this file.
//!
//! Model, in one paragraph. The host talks to `Sim` through `Mmio` (BAR0
//! offsets after the driver's remap; the mock decodes the same fixed table and
//! L1 window as `__mt7921_reg_addr`, so a wrong remap is caught) and the sim
//! reads/writes descriptors and buffers through `DmaMem`. Writing a ring's
//! CPU index (CIDX) runs the consumer at once and deterministically: TX
//! descriptors are drained (MCU commands on ring 17, firmware-download
//! chunks on ring 16, frames on ring 0), responses and frames are posted to
//! RX ring 0 (events) and RX ring 2 (data) when the host has given buffers,
//! and `HOST_INT_STA` latches. Time is a counter that advances by one on every
//! register read (so "poll until N9_RDY" works with no sleeping) and by
//! `advance()`; delays (N9 ready, ROC grant, scan dwell) are in those ticks.
//!
//! Anything the host does wrong is recorded as a `SimErr` (read them with
//! `errors()`), never panics: tests assert the list is empty.
//!
//! Not modelled: the RXV rate bits of RX frames (RCPI only; `RxExtra::prxv0`
//! can set them), beacon offload, encryption (the air sees
//! frames as the host queued them; `deliver` hands over decrypted ones),
//! and an access point's side of a handshake (the tests plug one in through
//! the `Air` trait).

use alloc::boxed::Box;
use alloc::collections::{BTreeMap, VecDeque};
use alloc::vec::Vec;

use super::bus::{DmaMem, Mmio};
use super::fw::{self, Patch, PatchEnc, RamCode};
use super::mcu::{self, cmd, ext, uni, MCU_RXD_LEN};

// ---- registers (BAR0 offsets and chip addresses) ---------------------------

pub mod reg {
    pub const WFDMA0_BASE: u32 = 0xd4000;
    pub const WFDMA0_CHIP: u32 = 0x7c02_4000;
    pub const WFDMA0_SIZE: u32 = 0x1000;
    pub const HOST_INT_STA: u32 = 0x200;
    pub const HOST_INT_ENA: u32 = 0x204;
    pub const GLO_CFG: u32 = 0x208;
    pub const RST_DTX_PTR: u32 = 0x20c;
    pub const RST_DRX_PTR: u32 = 0x280;
    pub const MCU_CMD: u32 = 0x1f0;
    pub const TX_RING_BASE: u32 = 0x300;
    pub const RX_RING_BASE: u32 = 0x500;
    pub const RING_SIZE: u32 = 0x10;
    pub const GLO_CFG_TX_DMA_EN: u32 = 1 << 0;
    pub const GLO_CFG_TX_DMA_BUSY: u32 = 1 << 1;
    pub const GLO_CFG_RX_DMA_EN: u32 = 1 << 2;
    pub const GLO_CFG_RX_DMA_BUSY: u32 = 1 << 3;

    /// `MT_HIF_REMAP_L1` (bits 15:0 pick the 64 KiB chip window) and its BAR0 window.
    /// The register sits at BAR0 0xfe24c, inside the CONN_INFRA fixed window, i.e.
    /// chip address 0x7c00e24c; `__mt7921_reg_addr` passes it through unmapped.
    pub const HIF_REMAP_L1_BUS: u32 = 0xfe24c;
    pub const HIF_REMAP_L1: u32 = 0x7c00_e24c;
    pub const HIF_REMAP_BASE_L1: u32 = 0x40000;
    pub const SWDEF_MODE: u32 = 0x41f200 + 0x3c;

    pub const HW_CHIPID: u32 = 0x7001_0200;
    pub const HW_REV: u32 = 0x7001_0204;
    pub const HW_BOUND: u32 = 0x7001_0020;
    pub const CONN_ON_LPCTL: u32 = 0x7c06_0010;
    pub const LPCR_HOST_SET_OWN: u32 = 1 << 0;
    pub const LPCR_HOST_CLR_OWN: u32 = 1 << 1;
    pub const LPCR_HOST_OWN_SYNC: u32 = 1 << 2;
    pub const CONN_ON_MISC: u32 = 0x7c06_00f0;
    pub const TOP_MISC2_FW_PWR_ON: u32 = 1 << 0;
    pub const TOP_MISC2_FW_N9_ON: u32 = 1 << 1;
    pub const TOP_MISC2_FW_N9_RDY: u32 = 3;
    /// `MT_TOP_LPCR_HOST_BAND0`.
    pub const TOP_LPCR_HOST_BAND0: u32 = 0x1806_0010;
    pub const TOP_LPCR_HOST_FW_OWN: u32 = 1 << 0;
    pub const TOP_LPCR_HOST_DRV_OWN: u32 = 1 << 1;
    pub const WFSYS_SW_RST_B: u32 = 0x1800_0140;
    pub const WFSYS_SW_RST_B_BIT: u32 = 1 << 0;
    pub const WFSYS_SW_INIT_DONE: u32 = 1 << 4;

    /// `HOST_RX_DONE_INT_ENA<q>` / `HOST_TX_DONE_INT_ENA<q>`.
    pub const fn int_rx_done(q: usize) -> u32 {
        match q {
            0..=3 => 1 << q,
            4 | 5 => 1 << (18 + q),
            _ => 0,
        }
    }
    pub const fn int_tx_done(q: usize) -> u32 {
        match q {
            0..=14 => 1 << (4 + q),
            16 => 1 << 26,
            17 => 1 << 27,
            18 => 1 << 30,
            _ => 0,
        }
    }
}

/// `__mt7921_reg_addr` fixed table: (chip address, BAR0 offset, size).
const FIXED_MAP: &[(u32, u32, u32)] = &[
    (0x820d_0000, 0x30000, 0x10000),
    (0x820e_d000, 0x24800, 0x00800),
    (0x820e_4000, 0x21000, 0x00400),
    (0x820e_7000, 0x21e00, 0x00200),
    (0x820e_b000, 0x24200, 0x00400),
    (0x820e_2000, 0x20800, 0x00400),
    (0x820e_3000, 0x20c00, 0x00400),
    (0x820e_5000, 0x21400, 0x00800),
    (0x0040_0000, 0x80000, 0x10000),
    (0x0041_0000, 0x90000, 0x10000),
    (0x4000_0000, 0x70000, 0x10000),
    (0x5400_0000, 0x02000, 0x01000),
    (0x5500_0000, 0x03000, 0x01000),
    (0x5800_0000, 0x06000, 0x01000),
    (0x5900_0000, 0x07000, 0x01000),
    (0x7c00_0000, 0xf0000, 0x10000),
    (0x7c02_0000, 0xd0000, 0x10000),
    (0x7c06_0000, 0xe0000, 0x10000),
    (0x8002_0000, 0xb0000, 0x10000),
    (0x8102_0000, 0xc0000, 0x10000),
    (0x820c_0000, 0x08000, 0x04000),
    (0x820c_8000, 0x0c000, 0x02000),
    (0x820c_c000, 0x0e000, 0x01000),
    (0x820c_d000, 0x0f000, 0x01000),
    (0x7403_0000, 0x10000, 0x10000),
    (0x820c_e000, 0x21c00, 0x00200),
    (0x820c_f000, 0x22000, 0x01000),
    (0x820e_0000, 0x20000, 0x00400),
    (0x820e_1000, 0x20400, 0x00200),
    (0x820e_9000, 0x23400, 0x00200),
    (0x820e_a000, 0x24000, 0x00200),
    (0x820e_c000, 0x24600, 0x00200),
    (0x820f_0000, 0xa0000, 0x00400),
    (0x820f_1000, 0xa0600, 0x00200),
    (0x820f_2000, 0xa0800, 0x00400),
    (0x820f_3000, 0xa0c00, 0x00400),
    (0x820f_4000, 0xa1000, 0x00400),
    (0x820f_5000, 0xa1400, 0x00800),
    (0x820f_7000, 0xa1e00, 0x00200),
    (0x820f_9000, 0xa3400, 0x00200),
    (0x820f_a000, 0xa4000, 0x00200),
    (0x820f_b000, 0xa4200, 0x00400),
    (0x820f_c000, 0xa4600, 0x00200),
    (0x820f_d000, 0xa4800, 0x00800),
];

pub const CHIP_ID: u32 = 0x7961;
pub const CHIP_REV: u32 = 0x8a10;

// ---- descriptors ------------------------------------------------------------

const DMA_CTL_SD_LEN1: u32 = 0x3fff;
const DMA_CTL_SD_LEN0_SHIFT: u32 = 16;
const DMA_CTL_SD_LEN0: u32 = 0x3fff << 16;
const DMA_CTL_LAST_SEC0: u32 = 1 << 30;
const DMA_CTL_DMA_DONE: u32 = 1 << 31;
const DESC_LEN: u64 = 16;

pub const TXQ_DATA: usize = 0;
pub const TXQ_FWDL: usize = 16;
pub const TXQ_MCU_WM: usize = 17;
pub const RXQ_MCU: usize = 0;
pub const RXQ_DATA: usize = 2;
/// RX ring 4 (`MT_WFDMA0(0x540)`): TX-free notifications.
pub const RXQ_TXFREE: usize = 4;
const N_TXQ: usize = 20;
const N_RXQ: usize = 8;

#[derive(Clone, Copy, Default)]
struct Ring {
    base: u32,
    cnt: u32,
    cidx: u32,
    didx: u32,
}

impl Ring {
    fn valid(&self) -> bool {
        self.base != 0 && self.cnt != 0
    }
}

// ---- errors, faults, config -----------------------------------------------------

/// What the mock found wrong in the host's behaviour.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SimErr {
    /// A register access outside the remapped BAR0 space.
    BadRegAddr { addr: u32, write: bool },
    /// A DMA address that `DmaMem` does not back.
    DmaFault { addr: u64 },
    /// CIDX beyond the ring, or a ring used before base/size were set.
    BadRing { q: usize },
    /// Ring kicked while the matching DMA engine is off.
    DmaOff { q: usize },
    /// MCU message malformed (length, packet id, TXD fields).
    BadTxd,
    /// RX buffer smaller than the frame/event; the item was dropped.
    RxOverflow { q: usize, need: usize, have: usize },
    /// A command only the running firmware understands was sent to the ROM.
    NotReady { cmd: u32 },
    /// FW_SCATTER without a preceding init_download, or more bytes than announced.
    DownloadStray,
    DownloadOverflow { addr: u32 },
    /// init_download for an (addr, len) that is not a section/region of the file.
    UnknownSection { addr: u32, len: u32 },
    /// A section was announced twice, or out of file order.
    SectionOrder { addr: u32 },
    /// The `mode` word does not match the section's encryption.
    BadMode { addr: u32, mode: u32 },
    /// Bytes received differ from the file.
    DownloadMismatch { addr: u32 },
    /// Patch finish / firmware start with sections missing or short.
    DownloadIncomplete { addr: u32, got: u32, want: u32 },
    /// PATCH_SEM_CONTROL release without holding it, or a second get.
    SemState,
    /// FW_START_REQ with the wrong option/override address.
    BadStart { option: u32, addr: u32 },
    /// RAM start before the patch was finished (or semaphore still held).
    NoPatch,
    /// A command the firmware state machine rejects (reason).
    State(&'static str),
    /// A TLV whose length overruns the command or is below its fixed size.
    BadTlv { tag: u16 },
    /// TX data descriptor not in the connac2 layout: one buffer holding the
    /// TXD followed by the hardware TXP (`MT_TXD_SIZE + sizeof(hw_txp)`), the
    /// frame referenced from the TXP with a valid `msdu_id`.
    BadTxp,
    /// A TX token reused before its TX-free notification came back.
    TokenInUse { token: u16 },
}

/// Fault injection. Command ids are the `mcu::mcu_*_cmd()` values; the query
/// bit is ignored.
#[derive(Clone, Default)]
pub struct Faults {
    /// Run the command, drop its response ("lost event"); consumed once.
    pub lose_event: Vec<u32>,
    /// Swallow the command with no effect and no response (MCU timeout); consumed once.
    pub mcu_timeout: Vec<u32>,
    /// `PATCH_FINISH_REQ` reports a bad checksum (status 1) and the patch stays unapplied.
    pub bad_patch_crc: bool,
    /// The firmware never reaches N9_RDY after `FW_START_REQ`.
    pub no_n9_rdy: bool,
    /// ROC requests are acknowledged but never granted.
    pub roc_never_granted: bool,
    /// Firmware asserts (coredump event, then dead) on this command.
    pub assert_on: Option<u32>,
    /// Never post TX-free notifications (the host must not leak tokens silently).
    pub no_tx_free: bool,
    /// Nobody acknowledges what the host sends; TX status reports say so.
    pub no_ack: bool,
    /// Never post the TX status reports the host asked for.
    pub no_txs: bool,
    /// The download ring takes one descriptor per 16 register reads instead of all at once.
    pub slow_fwdl: bool,
}

#[derive(Clone)]
pub struct SimConfig {
    pub mac: [u8; 6],
    pub chip_cap: u64,
    pub nic_phy: [u8; 8],
    pub has_6ghz: bool,
    /// Ticks between FW_START_REQ and N9_RDY.
    pub n9_rdy_delay: u32,
    pub roc_grant_delay: u32,
    /// Ticks of dwell per scanned channel.
    pub scan_dwell: u32,
    /// Country the firmware reports in SCAN_DONE (802.11d).
    pub alpha2: [u8; 2],
    /// Number of station records (WTBL entries).
    pub wtbl_size: u16,
    /// Efuse byte `MT_EE_HW_TYPE` (bit 0: chip package).
    pub hw_type: u8,
    /// `MT_HW_BOUND` (bit 7: this is an MT7920).
    pub hw_bound: u32,
}

impl Default for SimConfig {
    fn default() -> Self {
        SimConfig {
            mac: [0x02, 0x57, 0x53, 0x79, 0x21, 0x01],
            chip_cap: 0x0000_0000_0000_0003,
            nic_phy: [0x1, 0x2, 0x2, 0, 0, 0, 0, 0],
            has_6ghz: false,
            n9_rdy_delay: 3,
            roc_grant_delay: 2,
            scan_dwell: 2,
            alpha2: *b"00",
            wtbl_size: 20,
            hw_type: 0,
            hw_bound: 0,
        }
    }
}

// ---- the air ------------------------------------------------------------------

/// A frame as the radio received it.
#[derive(Clone, Debug)]
pub struct AirFrame {
    pub frame: Vec<u8>,
    pub rssi: i8,
}

/// The medium: what a scan hears and how peers answer frames the host sends.
/// `StaticAir` is the stock implementation; the data-path lane plugs
/// `wifi_sim`'s AP (PSK/SAE/EAPOL) in here.
pub trait Air {
    /// Frames heard while dwelling on `chan` (band 1 = 2.4, 2 = 5, 3 = 6 GHz).
    fn on_scan_channel(&mut self, band: u8, chan: u8) -> Vec<AirFrame>;
    /// The host sent `frame` (802.11) on `chan`; frames to deliver back.
    fn on_tx(&mut self, frame: &[u8], chan: u8) -> Vec<AirFrame>;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Sec {
    Open,
    Wpa2Psk,
    Sae,
    Wpa3Transition,
}

#[derive(Clone, Debug)]
pub struct SimAp {
    pub ssid: Vec<u8>,
    pub bssid: [u8; 6],
    pub band: u8,
    pub chan: u8,
    pub rssi: i8,
    pub sec: Sec,
    pub hidden: bool,
}

fn put_ie(v: &mut Vec<u8>, id: u8, d: &[u8]) {
    v.push(id);
    v.push(d.len() as u8);
    v.extend_from_slice(d);
}

impl SimAp {
    pub fn freq_mhz(&self) -> u16 {
        match self.band {
            1 => 2407 + 5 * self.chan as u16,
            2 => 5000 + 5 * self.chan as u16,
            _ => 5950 + 5 * self.chan as u16,
        }
    }

    fn rsn(&self) -> Option<Vec<u8>> {
        let (akms, caps): (&[u8], u16) = match self.sec {
            Sec::Open => return None,
            Sec::Wpa2Psk => (&[2], 0),
            Sec::Sae => (&[8], 0x00c0),
            Sec::Wpa3Transition => (&[2, 8], 0x0080),
        };
        let mut r = alloc::vec![1u8, 0, 0x00, 0x0f, 0xac, 4, 1, 0, 0x00, 0x0f, 0xac, 4];
        r.extend_from_slice(&(akms.len() as u16).to_le_bytes());
        for &a in akms {
            r.extend_from_slice(&[0x00, 0x0f, 0xac, a]);
        }
        r.extend_from_slice(&caps.to_le_bytes());
        Some(r)
    }

    /// Beacon (`probe_resp` false) or probe response body + header.
    pub fn beacon_frame(&self, probe_resp: bool, da: &[u8; 6], seq: u16) -> Vec<u8> {
        let mut f = Vec::new();
        f.extend_from_slice(&(if probe_resp { 0x0050u16 } else { 0x0080 }).to_le_bytes());
        f.extend_from_slice(&0u16.to_le_bytes());
        f.extend_from_slice(da);
        f.extend_from_slice(&self.bssid);
        f.extend_from_slice(&self.bssid);
        f.extend_from_slice(&(seq << 4).to_le_bytes());
        f.extend_from_slice(&0x1234_5678_9abcu64.to_le_bytes());
        f.extend_from_slice(&100u16.to_le_bytes());
        let cap = 0x0401u16 | if self.sec == Sec::Open { 0 } else { 0x0010 };
        f.extend_from_slice(&cap.to_le_bytes());
        // A hidden AP beacons a zero-length SSID; a probe response names it.
        if self.hidden && !probe_resp {
            put_ie(&mut f, 0, &[]);
        } else {
            put_ie(&mut f, 0, &self.ssid);
        }
        put_ie(&mut f, 1, &[0x82, 0x84, 0x8b, 0x96, 0x0c, 0x12, 0x18, 0x24]);
        if self.band == 1 {
            put_ie(&mut f, 3, &[self.chan]);
        }
        put_ie(&mut f, 50, &[0x30, 0x48, 0x60, 0x6c]);
        if let Some(r) = self.rsn() {
            put_ie(&mut f, 48, &r);
        }
        f
    }
}

/// Fixed set of APs; answers probe requests, open authentication and
/// (re)association. Everything else is logged in `tx_seen`.
pub struct StaticAir {
    pub aps: Vec<SimAp>,
    pub tx_seen: Vec<Vec<u8>>,
    seq: u16,
}

impl StaticAir {
    pub fn new(aps: Vec<SimAp>) -> StaticAir {
        StaticAir { aps, tx_seen: Vec::new(), seq: 0 }
    }
    fn next_seq(&mut self) -> u16 {
        self.seq = (self.seq + 1) & 0xfff;
        self.seq
    }
}

fn mgmt(fc: u16, da: &[u8], sa: &[u8], bssid: &[u8], seq: u16) -> Vec<u8> {
    let mut f = Vec::new();
    f.extend_from_slice(&fc.to_le_bytes());
    f.extend_from_slice(&0u16.to_le_bytes());
    f.extend_from_slice(da);
    f.extend_from_slice(sa);
    f.extend_from_slice(bssid);
    f.extend_from_slice(&(seq << 4).to_le_bytes());
    f
}

impl Air for StaticAir {
    fn on_scan_channel(&mut self, band: u8, chan: u8) -> Vec<AirFrame> {
        let mut out = Vec::new();
        let n = self.aps.len();
        for i in 0..n {
            if self.aps[i].band == band && self.aps[i].chan == chan {
                let seq = self.next_seq();
                let ap = self.aps[i].clone();
                out.push(AirFrame { frame: ap.beacon_frame(false, &[0xff; 6], seq), rssi: ap.rssi });
            }
        }
        out
    }

    fn on_tx(&mut self, frame: &[u8], chan: u8) -> Vec<AirFrame> {
        self.tx_seen.push(frame.to_vec());
        let mut out = Vec::new();
        if frame.len() < 24 {
            return out;
        }
        let fc = u16::from_le_bytes([frame[0], frame[1]]);
        if fc & 0x000c != 0 {
            return out; // not management
        }
        let subtype = (fc >> 4) & 0xf;
        let da: [u8; 6] = frame[4..10].try_into().unwrap();
        let sa: [u8; 6] = frame[10..16].try_into().unwrap();
        let bssid: [u8; 6] = frame[16..22].try_into().unwrap();
        let seq = self.next_seq();
        let on_chan: Vec<SimAp> = self.aps.iter().filter(|a| a.chan == chan).cloned().collect();
        match subtype {
            4 => {
                // probe request: SSID IE at 24
                let ssid = frame.get(24..).and_then(|b| if b.len() >= 2 && b[0] == 0 { b.get(2..2 + b[1] as usize) } else { None });
                for ap in &on_chan {
                    let wildcard = ssid.map_or(true, |s| s.is_empty());
                    let exact = ssid == Some(&ap.ssid[..]);
                    if (da == [0xff; 6] || da == ap.bssid) && (exact || (wildcard && !ap.hidden)) {
                        out.push(AirFrame { frame: ap.beacon_frame(true, &sa, seq), rssi: ap.rssi });
                    }
                }
            }
            11 => {
                // Authentication, open system only: {alg, seq, status}
                if frame.len() >= 30 && on_chan.iter().any(|a| a.bssid == bssid) {
                    let alg = u16::from_le_bytes([frame[24], frame[25]]);
                    let s = u16::from_le_bytes([frame[26], frame[27]]);
                    let ap = on_chan.iter().find(|a| a.bssid == bssid).unwrap();
                    if alg == 0 && s == 1 {
                        let mut r = mgmt(0x00b0, &sa, &bssid, &bssid, seq);
                        r.extend_from_slice(&[0, 0, 2, 0, 0, 0]);
                        out.push(AirFrame { frame: r, rssi: ap.rssi });
                    }
                }
            }
            0 | 2 => {
                if let Some(ap) = on_chan.iter().find(|a| a.bssid == bssid) {
                    let mut r = mgmt(if subtype == 0 { 0x0010 } else { 0x0030 }, &sa, &bssid, &bssid, seq);
                    r.extend_from_slice(&0x0431u16.to_le_bytes());
                    r.extend_from_slice(&0u16.to_le_bytes()); // status success
                    r.extend_from_slice(&0xc001u16.to_le_bytes()); // aid 1
                    put_ie(&mut r, 1, &[0x82, 0x84, 0x8b, 0x96, 0x0c, 0x12, 0x18, 0x24]);
                    out.push(AirFrame { frame: r, rssi: ap.rssi });
                }
            }
            _ => {}
        }
        out
    }
}

// ---- firmware state ---------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DevState {
    pub omac_idx: u8,
    pub band_idx: u8,
    pub mac: [u8; 6],
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BssState {
    pub omac_idx: u8,
    pub band_idx: u8,
    pub conn_type: u32,
    pub conn_state: u8,
    pub bmc_wlan_idx: u16,
    pub sta_idx: u16,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeyRec {
    pub cipher_id: u8,
    pub key_id: u8,
    pub key: Vec<u8>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StaState {
    pub bss_idx: u8,
    pub conn_type: u32,
    pub conn_state: u8,
    pub aid: u16,
    pub peer: [u8; 6],
    /// `STA_REC_STATE` (0 none, 1 auth, 2 assoc, 3 authorized in mac80211 terms).
    pub state: u8,
    pub keys: Vec<KeyRec>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RocState {
    pub bss_idx: u8,
    pub token: u8,
    pub chan: u8,
    pub band: u8,
    pub granted: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TxFrame {
    pub txd: Vec<u8>,
    pub frame: Vec<u8>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CmdRec {
    /// `mcu::mcu_*_cmd()` form (query bit stripped).
    pub key: u32,
    pub seq: u8,
    pub len: usize,
}

struct Download {
    addr: u32,
    len: u32,
    data: Vec<u8>,
    /// Index into the patch sections or RAM regions.
    idx: usize,
    patch: bool,
}

#[derive(Clone)]
struct ScanJob {
    seq_num: u8,
    chans: Vec<(u8, u8)>,
    next: usize,
}

enum Act {
    N9Rdy,
    RocGrant { bss: u8, token: u8, chan: u8, reqtype: u8, interval: u32 },
    Scan(ScanJob),
}

struct Timer {
    due: u64,
    act: Act,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum FwMode {
    Rom,
    Running,
    Dead,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Class {
    Plain,
    Ext,
    Ce,
    Uni,
}

struct Cmd {
    class: Class,
    id: u8,
    ext_id: u8,
    query: bool,
    wa: bool,
    seq: u8,
    key: u32,
}

pub struct Sim<M: DmaMem> {
    mem: M,
    cfg: SimConfig,
    patch_file: Vec<u8>,
    patch: Patch,
    ram_file: Vec<u8>,
    ram: RamCode,
    pub faults: Faults,
    air: Box<dyn Air>,
    errors: Vec<SimErr>,

    now: u64,
    timers: Vec<Timer>,
    regs: BTreeMap<u32, u32>,
    tx: [Ring; N_TXQ],
    rx: [Ring; N_RXQ],
    glo_cfg: u32,
    int_sta: u32,
    int_ena: u32,
    l1: u32,
    drv_own: bool,
    wfsys_rst: u32,
    ev_q: VecDeque<Vec<u8>>,
    rx_q: VecDeque<Vec<u8>>,
    free_q: VecDeque<Vec<u8>>,
    tokens: Vec<u16>,

    mode: FwMode,
    n9_rdy: bool,
    sem_held: bool,
    patch_done: bool,
    patch_next: usize,
    ram_next: usize,
    ram_started: bool,
    dl: Option<Download>,
    dl_bytes_total: u64,
    cur_chan: u8,
    /// The operating channel of the BSS, 0 = none.
    bss_chan: u8,

    dev: Option<DevState>,
    bss: BTreeMap<u8, BssState>,
    sta: BTreeMap<u16, StaState>,
    roc: Option<RocState>,
    scan_busy: bool,
    pub cmd_log: Vec<CmdRec>,
    pub unknown_cmds: Vec<u32>,
    pub tx_frames: Vec<TxFrame>,
    pub rx_frames_sent: u32,
}

fn le16(b: &[u8], o: usize) -> u16 {
    u16::from_le_bytes([b[o], b[o + 1]])
}
fn le32(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]])
}

/// An MCU event as `mt76_connac2_mcu_rxd` lays it out (`MCU_RXD_LEN` header).
pub fn mk_event(eid: u8, seq: u8, option: u8, ext_eid: u8, s2d: u8, payload: &[u8]) -> Vec<u8> {
    let total = MCU_RXD_LEN + payload.len();
    let mut b = alloc::vec![0u8; total];
    let rxd0 = (total as u32 & 0xffff) | (PKT_TYPE_RX_EVENT << 27);
    b[0..4].copy_from_slice(&rxd0.to_le_bytes());
    b[24..26].copy_from_slice(&(total as u16).to_le_bytes());
    // 26..28 pkt_type_id left 0
    b[28] = eid;
    b[29] = seq;
    b[30] = option;
    b[32] = ext_eid;
    b[35] = s2d;
    b[MCU_RXD_LEN..].copy_from_slice(payload);
    b
}

/// Event id for the answer to command `id`: the command id itself, except where
/// that id is one `classify_rx_event` treats as unsolicited (the real firmware's
/// answers never are; they are matched by sequence number).
fn reid(id: u8) -> u8 {
    use mcu::event::*;
    match id {
        BSS_BEACON_LOSS | SCHED_SCAN_DONE | RSSI_NOTIFY | SCAN_DONE | TX_DONE | DBG_MSG | COREDUMP | LP_INFO | 0x06 => GENERIC,
        i => i,
    }
}

pub const PKT_TYPE_NORMAL: u32 = 2;
pub const PKT_TYPE_RX_EVENT: u32 = 7;

/// `MT_MSDU_ID_VALID` and the TXP length bits (`mt76_connac.h`).
pub const MSDU_ID_VALID: u16 = 1 << 15;
pub const TXD_LEN_LAST: u16 = 1 << 15;
pub const TXD_LEN_MASK: u16 = 0x0fff;
pub const PKT_TYPE_TXRX_NOTIFY: u32 = 6;

/// A TX-free notification (`PKT_TYPE_TXRX_NOTIFY`, `struct mt76_connac_tx_free`
/// + `MT_TX_FREE_*` words). Each entry is `(wlan_idx, msdu_id, status, count)`;
/// every entry emits a "pair" word naming the station, then its msdu word.
pub fn mk_tx_free(entries: &[(u16, u16, u8, u16)]) -> Vec<u8> {
    let words = entries.len() * 2;
    let total = 8 + words * 4;
    let mut b = alloc::vec![0u8; total];
    b[0..2].copy_from_slice(&(total as u16).to_le_bytes());
    let ctrl = (entries.len() as u16 & 0x3ff) | ((PKT_TYPE_TXRX_NOTIFY as u16) << 11);
    b[2..4].copy_from_slice(&ctrl.to_le_bytes());
    for (i, &(wcid, msdu, status, count)) in entries.iter().enumerate() {
        let pair = (1u32 << 31) | ((wcid as u32 & 0x3ff) << 14);
        let m = ((msdu as u32 & 0x7fff) << 16) | ((status as u32 & 3) << 13) | (count as u32 & 0x1fff);
        b[8 + i * 8..12 + i * 8].copy_from_slice(&pair.to_le_bytes());
        b[12 + i * 8..16 + i * 8].copy_from_slice(&m.to_le_bytes());
    }
    b
}

/// A TX status packet (`PKT_TYPE_TXS`): `(wlan_idx, packet id, acknowledged)`.
pub fn mk_txs(entries: &[(u16, u8, bool)]) -> Vec<u8> {
    let mut b = alloc::vec![0u8; 8 + entries.len() * 32]; // bounded: the simulator sends one record, tests a few
    let total = b.len() as u16;
    b[0..2].copy_from_slice(&total.to_le_bytes());
    for (r, &(wcid, pid, acked)) in b[8..].chunks_exact_mut(32).zip(entries) {
        // MT_TXS0_TX_STATUS_HOST, MT_TXS0_ACK_TIMEOUT
        r[0..4].copy_from_slice(&(1u32 << 15 | (!acked as u32) << 16).to_le_bytes());
        r[8..12].copy_from_slice(&((wcid as u32 & 0x3ff) << 16).to_le_bytes());
        r[15] = pid;
    }
    b
}

/// The RX data-ring encoding of a received 802.11 frame: RXD dwords 0..5, the
/// P-RXV group (2 dwords, RCPI in every chain byte of the second) and the
/// frame, 802.11 header intact (no header translation, no pad).
///
/// This is a legal subset of what `mt7921_mac_fill_rx` parses (groups are
/// optional, in the order 4, 1, 2, 3, 5); the real hardware also sends groups
/// 4 (frame control, seq, QoS), 1 (CCMP PN for decrypted frames) and 2 (TSF).
/// `RxExtra` below builds those too.
pub fn mk_rx_frame(frame: &[u8], rssi: i8) -> Vec<u8> {
    mk_rx_frame_ch(frame, rssi, 0)
}

/// As `mk_rx_frame`, with the channel in `RXD3.CH_FREQ`.
pub fn mk_rx_frame_ch(frame: &[u8], rssi: i8, chan: u8) -> Vec<u8> {
    mk_rx_frame_ext(frame, rssi, chan, &RxExtra::default())
}

/// Optional RXD groups and flags for `mk_rx_frame_ext`.
#[derive(Clone, Default)]
pub struct RxExtra {
    /// GROUP_4: frame control, TA, seq ctrl, QoS control (read from the frame).
    pub group4: bool,
    /// GROUP_1: the 16-byte IV/PN block of a decrypted frame; `Some(pn)` sets
    /// `SEC_MODE` = CCMP and the PN, most significant byte first (the
    /// hardware block holds it reversed: block byte `i` = `pn[5 - i]`).
    pub ccmp_pn: Option<[u8; 6]>,
    /// `RXD1.KEY_ID` of a decrypted frame.
    pub key_id: u8,
    /// `RXD4.PAYLOAD_FORMAT`: 3 first, 2 middle, 1 last subframe of an A-MSDU.
    pub amsdu: u8,
    /// GROUP_2: TSF timestamp.
    pub timestamp: Option<u32>,
    /// Unicast to me (`RXD3.ADDR_TYPE = U2M`).
    pub u2m: bool,
    /// `RXD1.WLAN_IDX`.
    pub wlan_idx: u16,
    /// P-RXV dword 0 (rate, mode, nsts, ...); 0 = legacy 1M CCK.
    pub prxv0: u32,
}

pub const RXD1_GROUP_1: u32 = 1 << 11;
pub const RXD1_GROUP_2: u32 = 1 << 12;
pub const RXD1_GROUP_3: u32 = 1 << 13;
pub const RXD1_GROUP_4: u32 = 1 << 14;
pub const CIPHER_AES_CCMP: u32 = 4;

pub fn mk_rx_frame_ext(frame: &[u8], rssi: i8, chan: u8, x: &RxExtra) -> Vec<u8> {
    let mut hdr = alloc::vec![0u8; 24];
    let mut rxd1 = RXD1_GROUP_3 | (x.wlan_idx as u32 & 0x3ff);
    if x.group4 {
        rxd1 |= RXD1_GROUP_4;
        let fc = if frame.len() >= 2 { u16::from_le_bytes([frame[0], frame[1]]) } else { 0 };
        // dword 0: FRAME_CONTROL | TA_LO << 16, dword 1: TA_HI,
        // dword 2: SEQ_CTRL | QOS_CTL << 16, dword 3: HT control
        let mut g = [0u8; 16];
        g[0..2].copy_from_slice(&fc.to_le_bytes());
        if frame.len() >= 16 {
            g[2..6].copy_from_slice(&frame[10..14]);
            g[4..8].copy_from_slice(&frame[12..16]);
        }
        if frame.len() >= 24 {
            g[8..10].copy_from_slice(&frame[22..24]);
        }
        let qos = if fc & 0x0088 == 0x0088 && frame.len() >= 26 { u16::from_le_bytes([frame[24], frame[25]]) } else { 0 };
        g[10..12].copy_from_slice(&qos.to_le_bytes());
        hdr.extend_from_slice(&g);
    }
    if let Some(pn) = x.ccmp_pn {
        rxd1 |= RXD1_GROUP_1 | (CIPHER_AES_CCMP << 16) | (x.key_id as u32 & 3) << 21;
        let mut g = [0u8; 16];
        for i in 0..6 {
            g[i] = pn[5 - i];
        }
        hdr.extend_from_slice(&g);
    }
    if let Some(ts) = x.timestamp {
        rxd1 |= RXD1_GROUP_2;
        hdr.extend_from_slice(&ts.to_le_bytes());
        hdr.extend_from_slice(&[0u8; 4]);
    }
    // P-RXV (group 3): dword 0 rate bits, dword 1 the four RCPI bytes;
    // to_rssi(): dBm = rcpi / 2 - 110
    let rcpi = ((rssi as i32 + 110) * 2).clamp(0, 255) as u32;
    let v1 = rcpi | (rcpi << 8) | (rcpi << 16) | (rcpi << 24);
    hdr.extend_from_slice(&x.prxv0.to_le_bytes());
    hdr.extend_from_slice(&v1.to_le_bytes());

    let total = hdr.len() + frame.len();
    let rxd0 = (total as u32 & 0xffff) | (PKT_TYPE_NORMAL << 27);
    let mac_hdr_words = 12u32; // 24-byte header, in 2-byte units
    let rxd2 = mac_hdr_words << 8; // HDR_OFFSET (pad) 0, HDR_TRANS 0
    let rxd3 = ((chan as u32) << 8) | if x.u2m { 1 << 16 } else { 0 };
    hdr[0..4].copy_from_slice(&rxd0.to_le_bytes());
    hdr[4..8].copy_from_slice(&rxd1.to_le_bytes());
    hdr[8..12].copy_from_slice(&rxd2.to_le_bytes());
    hdr[12..16].copy_from_slice(&rxd3.to_le_bytes());
    hdr[16..20].copy_from_slice(&(x.amsdu as u32 & 3).to_le_bytes());
    let mut b = hdr;
    b.extend_from_slice(frame);
    b
}

impl<M: DmaMem> Sim<M> {
    pub fn new(cfg: SimConfig, patch_file: &[u8], ram_file: &[u8], mem: M) -> Result<Sim<M>, fw::FwError> {
        let patch = fw::parse_patch(patch_file)?;
        let ram = fw::parse_ram(ram_file)?;
        let mut s = Sim {
            mem,
            cfg,
            patch_file: patch_file.to_vec(),
            patch,
            ram_file: ram_file.to_vec(),
            ram,
            faults: Faults::default(),
            air: Box::new(StaticAir::new(Vec::new())),
            errors: Vec::new(),
            now: 0,
            timers: Vec::new(),
            regs: BTreeMap::new(),
            tx: [Ring::default(); N_TXQ],
            rx: [Ring::default(); N_RXQ],
            glo_cfg: 0,
            int_sta: 0,
            int_ena: 0,
            l1: 0,
            drv_own: false,
            wfsys_rst: reg::WFSYS_SW_RST_B_BIT | reg::WFSYS_SW_INIT_DONE,
            ev_q: VecDeque::new(),
            rx_q: VecDeque::new(),
            free_q: VecDeque::new(),
            tokens: Vec::new(),
            mode: FwMode::Rom,
            n9_rdy: false,
            sem_held: false,
            patch_done: false,
            patch_next: 0,
            ram_next: 0,
            ram_started: false,
            dl: None,
            dl_bytes_total: 0,
            cur_chan: 0,
            bss_chan: 0,
            dev: None,
            bss: BTreeMap::new(),
            sta: BTreeMap::new(),
            roc: None,
            scan_busy: false,
            cmd_log: Vec::new(),
            unknown_cmds: Vec::new(),
            tx_frames: Vec::new(),
            rx_frames_sent: 0,
        };
        s.reset_fw();
        Ok(s)
    }

    // ---- inspection -----------------------------------------------------------
    pub fn mem(&self) -> &M {
        &self.mem
    }
    pub fn mem_mut(&mut self) -> &mut M {
        &mut self.mem
    }
    pub fn set_air(&mut self, air: Box<dyn Air>) {
        self.air = air;
    }
    pub fn errors(&self) -> &[SimErr] {
        &self.errors
    }
    pub fn take_errors(&mut self) -> Vec<SimErr> {
        core::mem::take(&mut self.errors)
    }
    /// A WFDMA0 register as last written (prefetch / EXT_CTRL, DUMMY_CR, ...),
    /// no side effects. `ofs` is relative to the WFDMA0 block (0x600 = TX ring 0 EXT_CTRL).
    pub fn wfdma_reg(&self, ofs: u32) -> u32 {
        *self.regs.get(&(reg::WFDMA0_CHIP + ofs)).unwrap_or(&0)
    }

    /// A chip-space register that has no special model, as last written.
    pub fn chip_reg(&self, chip: u32) -> u32 {
        *self.regs.get(&chip).unwrap_or(&0)
    }

    pub fn glo_cfg(&self) -> u32 {
        self.glo_cfg
    }

    pub fn int_ena(&self) -> u32 {
        self.int_ena
    }

    pub fn mode(&self) -> FwMode {
        self.mode
    }
    pub fn n9_ready(&self) -> bool {
        self.n9_rdy
    }
    pub fn patch_applied(&self) -> bool {
        self.patch_done
    }
    pub fn sem_held(&self) -> bool {
        self.sem_held
    }
    pub fn dev(&self) -> Option<&DevState> {
        self.dev.as_ref()
    }
    pub fn bss(&self, idx: u8) -> Option<&BssState> {
        self.bss.get(&idx)
    }
    pub fn sta(&self, wlan_idx: u16) -> Option<&StaState> {
        self.sta.get(&wlan_idx)
    }
    pub fn roc(&self) -> Option<&RocState> {
        self.roc.as_ref()
    }
    pub fn scanning(&self) -> bool {
        self.scan_busy
    }
    pub fn now(&self) -> u64 {
        self.now
    }
    pub fn dl_bytes(&self) -> u64 {
        self.dl_bytes_total
    }
    pub fn driver_owns(&self) -> bool {
        self.drv_own
    }
    pub fn irq_pending(&self) -> bool {
        self.int_sta & self.int_ena != 0
    }
    pub fn config(&self) -> &SimConfig {
        &self.cfg
    }
    /// Pending events/frames the host has not had buffers for.
    pub fn backlog(&self) -> (usize, usize) {
        (self.ev_q.len(), self.rx_q.len())
    }
    pub fn tx_ring_idx(&self, q: usize) -> (u32, u32) {
        (self.tx[q].cidx, self.tx[q].didx)
    }
    pub fn rx_ring_idx(&self, q: usize) -> (u32, u32) {
        (self.rx[q].cidx, self.rx[q].didx)
    }

    // ---- time -----------------------------------------------------------------
    /// Advance the clock `n` ticks, firing what comes due.
    pub fn advance(&mut self, n: u32) {
        for _ in 0..n {
            self.now += 1;
            self.run_timers();
        }
    }

    fn run_timers(&mut self) {
        loop {
            let pos = self.timers.iter().position(|t| t.due <= self.now);
            let Some(p) = pos else { break };
            let t = self.timers.remove(p);
            self.fire(t.act);
        }
    }

    fn schedule(&mut self, delay: u32, act: Act) {
        if delay == 0 {
            self.fire(act);
        } else {
            self.timers.push(Timer { due: self.now + delay as u64, act });
        }
    }

    fn fire(&mut self, act: Act) {
        if self.mode == FwMode::Dead {
            return;
        }
        match act {
            Act::N9Rdy => {
                self.n9_rdy = true;
                self.mode = FwMode::Running;
            }
            Act::RocGrant { bss, token, chan, reqtype, interval } => {
                if let Some(r) = self.roc.as_mut() {
                    if r.bss_idx == bss && r.token == token {
                        r.granted = true;
                        self.cur_chan = chan;
                        let ev = roc_grant_event(bss, token, chan, reqtype, interval);
                        self.push_event(ev);
                    }
                }
            }
            Act::Scan(mut job) => {
                if !self.scan_busy {
                    return; // cancelled
                }
                if job.next < job.chans.len() {
                    let (band, chan) = job.chans[job.next];
                    job.next += 1;
                    let frames = self.air.on_scan_channel(band, chan);
                    for f in frames {
                        self.push_frame(mk_rx_frame_ch(&f.frame, f.rssi, chan));
                    }
                    let d = self.cfg.scan_dwell;
                    self.schedule(d, Act::Scan(job));
                } else {
                    self.finish_scan(job);
                }
            }
        }
    }

    fn finish_scan(&mut self, job: ScanJob) {
        self.scan_busy = false;
        let n = job.next.min(64);
        let mut p = alloc::vec![0u8; 20 + 64];
        p[0] = job.seq_num;
        p[4] = job.next as u8; // complete_channel_num
        p[5] = 0; // current_state: idle
        p[6] = 1; // version
        p[16] = 0;
        p[17] = self.cfg.alpha2[0];
        p[18] = self.cfg.alpha2[1];
        for i in 0..n {
            p[20 + i] = job.chans[i].1;
        }
        let ev = mk_event(mcu::event::SCAN_DONE, 0, 0, 0, 0, &p);
        self.push_event(ev);
    }

    // ---- fault / event injection --------------------------------------------------
    /// Firmware crash: a coredump event, then the MCU is dead until a WFSYS reset.
    pub fn inject_coredump(&mut self) {
        let ev = mk_event(mcu::event::COREDUMP, 0, 0, 0, 0, &[0u8; 16]);
        self.push_event(ev);
        self.mode = FwMode::Dead;
        self.n9_rdy = false;
        self.timers.clear();
        self.scan_busy = false;
    }

    pub fn inject_beacon_loss(&mut self, bss_idx: u8) {
        let ev = mk_event(mcu::event::BSS_BEACON_LOSS, 0, 0, 0, 0, &[bss_idx, 1, 0, 0, 0, 0, 0, 0]);
        self.push_event(ev);
    }

    /// An event as the firmware sends it (`mk_event`).
    pub fn inject_event(&mut self, ev: Vec<u8>) {
        self.push_event(ev);
    }

    /// A TX status or TX-free packet (`mk_txs`, `mk_tx_free`).
    pub fn inject_tx_report(&mut self, pkt: Vec<u8>) {
        self.free_q.push_back(pkt);
        self.deliver();
    }

    /// A received packet as the hardware builds it (`mk_rx_frame_ext`).
    pub fn inject_rx(&mut self, pkt: Vec<u8>) {
        self.push_frame(pkt);
    }

    // ---- events and RX ------------------------------------------------------------
    fn push_event(&mut self, ev: Vec<u8>) {
        self.ev_q.push_back(ev);
        self.deliver();
    }

    fn push_frame(&mut self, f: Vec<u8>) {
        self.rx_q.push_back(f);
        self.rx_frames_sent += 1;
        self.deliver();
    }

    fn deliver(&mut self) {
        while let Some(front) = self.ev_q.front() {
            let d = front.clone();
            if !self.rx_put(RXQ_MCU, &d) {
                break;
            }
            self.ev_q.pop_front();
        }
        while let Some(front) = self.rx_q.front() {
            let d = front.clone();
            if !self.rx_put(RXQ_DATA, &d) {
                break;
            }
            self.rx_q.pop_front();
        }
        while let Some(front) = self.free_q.front() {
            let d = front.clone();
            if !self.rx_put(RXQ_TXFREE, &d) {
                break;
            }
            self.free_q.pop_front();
        }
    }

    /// Put `data` in the next free RX descriptor of ring `q`. False: no buffer yet.
    fn rx_put(&mut self, q: usize, data: &[u8]) -> bool {
        if self.glo_cfg & reg::GLO_CFG_RX_DMA_EN == 0 {
            return false;
        }
        let r = self.rx[q];
        if !r.valid() || r.didx == r.cidx {
            return false;
        }
        let da = r.base as u64 + r.didx as u64 * DESC_LEN;
        let Some((buf0, ctrl, _, _)) = self.desc_read(da) else { return false };
        let cap = ((ctrl & DMA_CTL_SD_LEN0) >> DMA_CTL_SD_LEN0_SHIFT) as usize;
        if data.len() > cap {
            self.errors.push(SimErr::RxOverflow { q, need: data.len(), have: cap });
        } else {
            if !self.mem.write(buf0 as u64, data) {
                self.errors.push(SimErr::DmaFault { addr: buf0 as u64 });
                return true;
            }
            let nc = ((data.len() as u32) << DMA_CTL_SD_LEN0_SHIFT) | DMA_CTL_LAST_SEC0 | DMA_CTL_DMA_DONE;
            self.mem.write(da + 4, &nc.to_le_bytes());
            self.int_sta |= reg::int_rx_done(q);
        }
        let r = &mut self.rx[q];
        r.didx = (r.didx + 1) % r.cnt;
        true
    }

    fn desc_read(&mut self, addr: u64) -> Option<(u32, u32, u32, u32)> {
        let mut b = [0u8; 16];
        if !self.mem.read(addr, &mut b) {
            self.errors.push(SimErr::DmaFault { addr });
            return None;
        }
        Some((le32(&b, 0), le32(&b, 4), le32(&b, 8), le32(&b, 12)))
    }

    fn read_buf(&mut self, addr: u32, len: usize) -> Option<Vec<u8>> {
        let mut v = alloc::vec![0u8; len];
        if self.mem.read(addr as u64, &mut v) {
            Some(v)
        } else {
            self.errors.push(SimErr::DmaFault { addr: addr as u64 });
            None
        }
    }

    // ---- TX consumer --------------------------------------------------------------
    fn service(&mut self) {
        for q in 0..N_TXQ {
            self.kick_tx(q);
        }
        self.deliver();
    }

    fn kick_tx(&mut self, q: usize) {
        if self.faults.slow_fwdl {
            if q == TXQ_FWDL {
                return; // `rr` feeds it
            }
            if q == TXQ_MCU_WM && self.tx[q].cidx != self.tx[q].didx {
                // the ROM answers a command after the data queued before it
                self.consume_tx(TXQ_FWDL, u32::MAX);
            }
        }
        self.consume_tx(q, u32::MAX);
    }

    fn consume_tx(&mut self, q: usize, mut max: u32) {
        if self.tx[q].cidx == self.tx[q].didx {
            return;
        }
        if !self.tx[q].valid() {
            self.errors.push(SimErr::BadRing { q });
            return;
        }
        if self.glo_cfg & reg::GLO_CFG_TX_DMA_EN == 0 {
            return; // picked up when the engine is enabled
        }
        while self.tx[q].didx != self.tx[q].cidx && max > 0 {
            max -= 1;
            let r = self.tx[q];
            let da = r.base as u64 + r.didx as u64 * DESC_LEN;
            let Some((buf0, ctrl, buf1, _info)) = self.desc_read(da) else { return };
            let len0 = ((ctrl & DMA_CTL_SD_LEN0) >> DMA_CTL_SD_LEN0_SHIFT) as usize;
            let len1 = (ctrl & DMA_CTL_SD_LEN1) as usize;
            let b0 = self.read_buf(buf0, len0);
            let b1 = if ctrl & DMA_CTL_LAST_SEC0 == 0 && len1 > 0 { self.read_buf(buf1, len1) } else { None };
            // Advance first: a command may reset the rings (WFSYS reset).
            self.mem.write(da + 4, &(ctrl | DMA_CTL_DMA_DONE).to_le_bytes());
            let r = &mut self.tx[q];
            r.didx = (r.didx + 1) % r.cnt;
            self.int_sta |= reg::int_tx_done(q);
            if let Some(b0) = b0 {
                match q {
                    TXQ_FWDL => self.fw_scatter(&b0),
                    TXQ_MCU_WM => self.mcu_message(&b0),
                    TXQ_DATA => self.tx_data(b0, b1),
                    _ => {}
                }
            }
        }
    }

    /// The connac2 TX data layout, as `mt7921e_tx_prepare_skb` +
    /// `mt76_connac_write_hw_txp` + `mt76_dma_add_buf` produce it: ONE
    /// descriptor buffer (`LAST_SEC0`) holding the 32-byte TXD followed by the
    /// 32-byte hardware TXP (`msdu_id[4]`, two `{buf0,len0,len1,buf1}` pairs);
    /// the 802.11 frame is NOT a descriptor buffer, it is fetched from the
    /// addresses in the TXP (`len & 0xfff`, bit 15 marks the last one).
    fn tx_data(&mut self, txwi: Vec<u8>, extra: Option<Vec<u8>>) {
        const TXP_LEN: usize = 32;
        if extra.is_some() || txwi.len() != mcu::TXD_HW_LEN + TXP_LEN {
            self.errors.push(SimErr::BadTxp);
            return;
        }
        let txd = txwi[..mcu::TXD_HW_LEN].to_vec();
        let txp = &txwi[mcu::TXD_HW_LEN..];
        let msdu = le16(txp, 0);
        if msdu & MSDU_ID_VALID == 0 {
            self.errors.push(SimErr::BadTxp);
            return;
        }
        let token = msdu & !MSDU_ID_VALID;
        let mut frame = Vec::new();
        let mut last = false;
        'ptrs: for i in 0..2 {
            let p = &txp[8 + i * 12..8 + (i + 1) * 12];
            for (addr, len) in [(le32(p, 0), le16(p, 4)), (le32(p, 8), le16(p, 6))] {
                if len == 0 && addr == 0 {
                    break 'ptrs;
                }
                last = len & TXD_LEN_LAST != 0;
                match self.read_buf(addr, (len & TXD_LEN_MASK) as usize) {
                    Some(mut b) => frame.append(&mut b),
                    None => return,
                }
                if last {
                    break 'ptrs;
                }
            }
        }
        if !last || frame.is_empty() {
            self.errors.push(SimErr::BadTxp);
            return;
        }
        if self.tokens.contains(&token) {
            self.errors.push(SimErr::TokenInUse { token });
        } else {
            self.tokens.push(token);
        }
        let chan = self.cur_chan;
        let resp = self.air.on_tx(&frame, chan);
        let wcid = le32(&txd, 4) as u16 & 0x3ff;
        let status = le32(&txd, 20);
        self.tx_frames.push(TxFrame { txd, frame });
        if !self.faults.no_tx_free {
            self.tokens.retain(|&t| t != token);
            self.free_q.push_back(mk_tx_free(&[(wcid, token, 0, 1)]));
        }
        if status & 1 << 10 != 0 && !self.faults.no_txs {
            self.free_q.push_back(mk_txs(&[(wcid, status as u8, !self.faults.no_ack)]));
        }
        for f in resp {
            self.push_frame(mk_rx_frame_ch(&f.frame, f.rssi, chan));
        }
        self.deliver();
    }

    // ---- WFSYS reset / ROM state -------------------------------------------------------
    fn reset_fw(&mut self) {
        self.mode = FwMode::Rom;
        self.n9_rdy = false;
        self.sem_held = false;
        self.patch_done = false;
        self.patch_next = 0;
        self.ram_next = 0;
        self.ram_started = false;
        self.dl = None;
        self.dev = None;
        self.bss.clear();
        self.sta.clear();
        self.roc = None;
        self.scan_busy = false;
        self.timers.clear();
        self.ev_q.clear();
        self.rx_q.clear();
        self.free_q.clear();
        self.tokens.clear();
        self.cur_chan = 0;
        self.bss_chan = 0;
    }

    // ---- download accounting (ROM) ------------------------------------------------------
    fn init_download(&mut self, addr: u32, len: u32, mode: u32) {
        self.finish_dl(false);
        // Patch sections come first; once the patch is applied (or was already) the RAM follows.
        let patch = !self.patch_done;
        let found = if patch {
            self.patch_sect_for(addr, len)
        } else {
            self.ram_idx_for(addr, len)
        };
        let Some(idx) = found else {
            self.errors.push(SimErr::UnknownSection { addr, len });
            return;
        };
        let want = if patch { self.patch_next } else { self.ram_next_dl() };
        if idx != want {
            self.errors.push(SimErr::SectionOrder { addr });
        }
        // The mode word must agree with the section's encryption.
        let enc_bit = mode & mcu::DL_MODE_ENCRYPT != 0;
        let (want_enc, key) = if patch {
            match self.patch.sections[idx].enc() {
                PatchEnc::Plain => (false, 0),
                PatchEnc::Aes(k) => (true, k as u32),
                PatchEnc::Scramble(_) | PatchEnc::Unknown(_) => (true, 0),
            }
        } else {
            let r = &self.ram.regions[idx];
            (r.encrypted(), r.key_idx() as u32)
        };
        let key_ok = !want_enc || !enc_bit || key == 0 || (mode & mcu::DL_MODE_KEY_IDX) >> mcu::DL_MODE_KEY_IDX_SHIFT == key;
        if enc_bit != want_enc || !key_ok {
            self.errors.push(SimErr::BadMode { addr, mode });
        }
        self.dl = Some(Download { addr, len, data: Vec::new(), idx, patch });
    }

    fn patch_sect_for(&self, addr: u32, len: u32) -> Option<usize> {
        self.patch.sections.iter().position(|s| s.addr == addr && s.len == len)
    }
    fn ram_idx_for(&self, addr: u32, len: u32) -> Option<usize> {
        self.ram.regions.iter().position(|r| r.downloadable() && r.addr == addr && r.len == len)
    }
    /// Index of the next downloadable RAM region.
    fn ram_next_dl(&self) -> usize {
        self.ram.regions.iter().enumerate().filter(|(_, r)| r.downloadable()).map(|(i, _)| i).nth(self.ram_next).unwrap_or(usize::MAX)
    }

    fn fw_scatter(&mut self, chunk: &[u8]) {
        if self.mode != FwMode::Rom {
            self.errors.push(SimErr::NotReady { cmd: mcu::mcu_cmd(cmd::FW_SCATTER) });
            return;
        }
        let Some(d) = self.dl.as_mut() else {
            self.errors.push(SimErr::DownloadStray);
            return;
        };
        d.data.extend_from_slice(chunk);
        self.dl_bytes_total += chunk.len() as u64;
        if d.data.len() as u32 > d.len {
            let a = d.addr;
            self.errors.push(SimErr::DownloadOverflow { addr: a });
        }
    }

    /// Close the current download: check size and content against the file.
    /// `must`: an unfinished one is an error.
    fn finish_dl(&mut self, must: bool) -> bool {
        let Some(d) = self.dl.take() else { return true };
        let mut ok = true;
        if d.data.len() as u32 != d.len {
            ok = false;
            if d.data.len() as u32 <= d.len {
                self.errors.push(SimErr::DownloadIncomplete { addr: d.addr, got: d.data.len() as u32, want: d.len });
            }
        } else {
            let want: &[u8] = if d.patch {
                let s = &self.patch.sections[d.idx];
                let r = s.data();
                self.patch_file.get(r.start..r.start + (d.len as usize).min(r.len())).unwrap_or(&[])
            } else {
                let r = &self.ram.regions[d.idx];
                self.ram_file.get(r.data()).unwrap_or(&[])
            };
            if want != &d.data[..] {
                ok = false;
                self.errors.push(SimErr::DownloadMismatch { addr: d.addr });
            }
        }
        if ok {
            if d.patch {
                self.patch_next = d.idx + 1;
            } else {
                self.ram_next += 1;
            }
        }
        let _ = must;
        ok
    }

    // ---- MCU commands -----------------------------------------------------------------
    fn mcu_message(&mut self, b: &[u8]) {
        if b.len() < mcu::UNI_TXD_LEN {
            self.errors.push(SimErr::BadTxd);
            return;
        }
        let d0 = le32(b, 0);
        if (d0 & 0xffff) as usize != b.len() || b[37] != mcu::MCU_PKT_ID || le16(b, 32) as usize != b.len() - mcu::TXD_HW_LEN {
            self.errors.push(SimErr::BadTxd);
            return;
        }
        let seq = b[39];
        let uni_fmt = b[43] & mcu::MCU_CMD_UNI != 0;
        let (c, payload) = if uni_fmt {
            let id = le16(b, 34) as u8;
            (Cmd { class: Class::Uni, id, ext_id: 0, query: false, wa: false, seq, key: mcu::mcu_uni_cmd(id as u32) }, &b[mcu::UNI_TXD_LEN..])
        } else {
            if b.len() < mcu::MCU_TXD_LEN {
                self.errors.push(SimErr::BadTxd);
                return;
            }
            let id = b[36];
            let ext_id = b[41];
            let set_query = b[38];
            let wa = b[42] == mcu::MCU_S2D_H2C;
            let class = if ext_id != 0 {
                Class::Ext
            } else if set_query != mcu::MCU_Q_NA {
                Class::Ce
            } else {
                Class::Plain
            };
            let mut key = match class {
                Class::Ext => mcu::mcu_ext_cmd(ext_id as u32),
                Class::Ce => mcu::mcu_ce_cmd(id as u32),
                _ => mcu::mcu_cmd(id as u32),
            };
            if wa {
                key |= mcu::CMD_FIELD_WA;
            }
            (Cmd { class, id, ext_id, query: set_query == mcu::MCU_Q_QUERY, wa, seq, key }, &b[mcu::MCU_TXD_LEN..])
        };
        self.cmd_log.push(CmdRec { key: c.key, seq, len: payload.len() });
        let payload = payload.to_vec();
        self.run_cmd(&c, &payload);
    }

    fn take_fault(list: &mut Vec<u32>, key: u32) -> bool {
        if let Some(p) = list.iter().position(|&k| k & !mcu::CMD_FIELD_QUERY == key) {
            list.remove(p);
            true
        } else {
            false
        }
    }

    fn run_cmd(&mut self, c: &Cmd, p: &[u8]) {
        if self.mode == FwMode::Dead {
            return;
        }
        if Self::take_fault(&mut self.faults.mcu_timeout, c.key) {
            return;
        }
        if self.faults.assert_on.map_or(false, |k| k & !mcu::CMD_FIELD_QUERY == c.key) {
            self.faults.assert_on = None;
            self.inject_coredump();
            return;
        }
        let lose = Self::take_fault(&mut self.faults.lose_event, c.key);
        let rom_cmd = c.class == Class::Plain
            && matches!(
                c.id as u32,
                cmd::TARGET_ADDRESS_LEN_REQ | cmd::FW_START_REQ | cmd::INIT_ACCESS_REG | cmd::NIC_POWER_CTRL | cmd::PATCH_START_REQ | cmd::PATCH_FINISH_REQ | cmd::PATCH_SEM_CONTROL | cmd::RESTART_DL_REQ
            );
        if self.mode == FwMode::Rom && !rom_cmd {
            self.errors.push(SimErr::NotReady { cmd: c.key });
            return;
        }
        let resp = if self.mode == FwMode::Rom { self.rom_cmd(c, p) } else { self.fw_cmd(c, p) };
        if let Some(r) = resp {
            if !lose && self.mode != FwMode::Dead {
                self.push_event(r);
            }
        }
    }

    fn rom_cmd(&mut self, c: &Cmd, p: &[u8]) -> Option<Vec<u8>> {
        let id = c.id as u32;
        let ack = |status: u8| mk_event(reid(c.id), c.seq, 0, status, 0, &[]);
        match id {
            cmd::PATCH_SEM_CONTROL => {
                let get = p.len() >= 4 && le32(p, 0) == mcu::PATCH_SEM_GET;
                let st = if get {
                    if self.patch_done {
                        mcu::PATCH_IS_DL
                    } else if self.sem_held {
                        mcu::PATCH_NOT_DL_SEM_FAIL
                    } else {
                        self.sem_held = true;
                        mcu::PATCH_NOT_DL_SEM_SUCCESS
                    }
                } else {
                    if !self.sem_held {
                        self.errors.push(SimErr::SemState);
                    }
                    self.sem_held = false;
                    mcu::PATCH_REL_SEM_SUCCESS
                };
                Some(ack(st as u8))
            }
            cmd::PATCH_START_REQ | cmd::TARGET_ADDRESS_LEN_REQ => {
                if p.len() >= 12 {
                    if id == cmd::PATCH_START_REQ && !self.sem_held && !self.patch_done {
                        self.errors.push(SimErr::SemState);
                    }
                    self.init_download(le32(p, 0), le32(p, 4), le32(p, 8));
                } else {
                    self.errors.push(SimErr::BadTxd);
                }
                Some(mk_event(reid(c.id), c.seq, 0, 0, 0, &[]))
            }
            cmd::PATCH_FINISH_REQ => {
                let mut ok = self.finish_dl(true);
                if self.patch_next != self.patch.sections.len() {
                    ok = false;
                    let a = self.patch.sections.get(self.patch_next).map_or(0, |s| s.addr);
                    let want = self.patch.sections.get(self.patch_next).map_or(0, |s| s.len);
                    self.errors.push(SimErr::DownloadIncomplete { addr: a, got: 0, want });
                }
                if self.faults.bad_patch_crc {
                    ok = false;
                }
                if ok {
                    self.patch_done = true;
                }
                Some(ack(if ok { 0 } else { 1 }))
            }
            cmd::FW_START_REQ => {
                self.finish_dl(true);
                if !self.patch_done || self.sem_held {
                    self.errors.push(SimErr::NoPatch);
                }
                let (option, addr) = if p.len() >= 8 { (le32(p, 0), le32(p, 4)) } else { (0, 0) };
                // Every downloadable region must have arrived, in order.
                let n_dl = self.ram.regions.iter().filter(|r| r.downloadable()).count();
                if self.ram_next != n_dl {
                    let r = self.ram.regions.iter().filter(|r| r.downloadable()).nth(self.ram_next);
                    self.errors.push(SimErr::DownloadIncomplete { addr: r.map_or(0, |r| r.addr), got: 0, want: r.map_or(0, |r| r.len) });
                } else {
                    let ov = self.ram.regions.iter().find(|r| r.override_addr()).map(|r| r.addr);
                    let good = match ov {
                        Some(a) => option & mcu::FW_START_OVERRIDE != 0 && addr == a,
                        None => option & mcu::FW_START_OVERRIDE == 0,
                    };
                    if !good {
                        self.errors.push(SimErr::BadStart { option, addr });
                    } else if !self.faults.no_n9_rdy {
                        self.ram_started = true;
                        let d = self.cfg.n9_rdy_delay;
                        self.schedule(d, Act::N9Rdy);
                    }
                }
                Some(mk_event(reid(c.id), c.seq, 0, 0, 0, &[]))
            }
            cmd::RESTART_DL_REQ => {
                // mt76_connac_mcu_restart: back to the start of the RAM download.
                self.dl = None;
                self.ram_next = 0;
                Some(mk_event(reid(c.id), c.seq, 0, 0, 0, &[]))
            }
            _ => Some(mk_event(reid(c.id), c.seq, 0, 0, 0, &[])),
        }
    }

    fn uni_ack(&self, c: &Cmd, status: u32) -> Vec<u8> {
        let mut p = alloc::vec![c.id, 0, 0, 0];
        p.extend_from_slice(&status.to_le_bytes());
        mk_event(0x6, c.seq, mcu::MCU_UNI_CMD_EVENT, 0, 0, &p)
    }

    fn fail(&mut self, why: &'static str) -> u32 {
        self.errors.push(SimErr::State(why));
        22 // EINVAL
    }

    fn fw_cmd(&mut self, c: &Cmd, p: &[u8]) -> Option<Vec<u8>> {
        match c.class {
            Class::Uni => {
                let status = match c.id as u32 {
                    uni::DEV_INFO_UPDATE => self.uni_dev_info(p),
                    uni::BSS_INFO_UPDATE => self.uni_bss_info(p),
                    uni::STA_REC_UPDATE => self.uni_sta_rec(p),
                    uni::ROC => self.uni_roc(p),
                    _ => {
                        self.unknown_cmds.push(c.key);
                        0
                    }
                };
                Some(self.uni_ack(c, status))
            }
            Class::Ce => match c.id as u32 {
                mcu::ce::GET_NIC_CAPAB => Some(mk_event(reid(c.id), c.seq, 0, 0, 0, &self.nic_capab())),
                mcu::ce::START_HW_SCAN => {
                    let st = self.hw_scan(p);
                    Some(mk_event(reid(c.id), c.seq, 0, 0, 0, &st.to_le_bytes()).into_iter().collect())
                }
                mcu::ce::CANCEL_HW_SCAN => {
                    if self.scan_busy {
                        let seq_num = self.timers.iter().find_map(|t| if let Act::Scan(j) = &t.act { Some(j.clone()) } else { None });
                        self.timers.retain(|t| !matches!(t.act, Act::Scan(_)));
                        if let Some(j) = seq_num {
                            self.finish_scan(j);
                        } else {
                            self.scan_busy = false;
                        }
                    }
                    Some(mk_event(reid(c.id), c.seq, 0, 0, 0, &[]))
                }
                mcu::ce::SET_CLC => {
                    if p.len() < 76 || le16(p, 2) as usize != p.len() {
                        self.errors.push(SimErr::State("SET_CLC length"));
                    }
                    // 4 bytes, then struct mt7921_clc_info_tlv: every channel range allowed
                    let mut r = alloc::vec![0u8; 4 + 68];
                    r[8] = 0x1f;
                    Some(mk_event(reid(c.id), c.seq, 0, 0, 0, &r))
                }
                _ => {
                    self.unknown_cmds.push(c.key);
                    Some(mk_event(reid(c.id), c.seq, 0, 0, 0, &[]))
                }
            },
            Class::Ext => {
                if c.ext_id as u32 != ext::EFUSE_BUFFER_MODE && c.wa {
                    self.unknown_cmds.push(c.key);
                }
                let mut p = p.to_vec(); // bounded: a command
                if c.ext_id as u32 == ext::EFUSE_ACCESS && p.len() >= 24 {
                    // struct mt7921_mcu_eeprom_info: the same layout both ways
                    p[4] = 1;
                    if le32(&p, 0) == mcu::EE_HW_TYPE & !15 {
                        p[8 + (mcu::EE_HW_TYPE & 15) as usize] = self.cfg.hw_type;
                    }
                } else {
                    p.clear();
                }
                Some(mk_event(0xed, c.seq, 0, c.ext_id, 0, &p))
            }
            Class::Plain => {
                // PATCH_*/FW_START after the firmware runs: harmless acks, but stray.
                self.unknown_cmds.push(c.key);
                Some(mk_event(reid(c.id), c.seq, 0, 0, 0, &[]))
            }
        }
        .map(|e| {
            let _ = c.query;
            e
        })
    }

    fn nic_capab(&self) -> Vec<u8> {
        let mut els: Vec<(u32, Vec<u8>)> = Vec::new();
        els.push((mcu::MT_NIC_CAP_MAC_ADDR, self.cfg.mac.to_vec()));
        els.push((mcu::MT_NIC_CAP_PHY, self.cfg.nic_phy.to_vec()));
        els.push((mcu::MT_NIC_CAP_6G, alloc::vec![self.cfg.has_6ghz as u8]));
        els.push((mcu::MT_NIC_CAP_CHIP_CAP, self.cfg.chip_cap.to_le_bytes().to_vec()));
        let mut o = alloc::vec![0u8; 4];
        o[0..2].copy_from_slice(&(els.len() as u16).to_le_bytes());
        for (t, d) in els {
            o.extend_from_slice(&t.to_le_bytes());
            o.extend_from_slice(&(d.len() as u32).to_le_bytes());
            o.extend_from_slice(&d);
        }
        o
    }

    // ---- TLV walk ------------------------------------------------------------------------
    /// (tag, body incl. the 4-byte header) for each TLV from `off`.
    fn tlvs<'a>(&mut self, p: &'a [u8], mut off: usize) -> Vec<(u16, &'a [u8])> {
        let mut v = Vec::new();
        while off + 4 <= p.len() {
            let tag = le16(p, off);
            let len = le16(p, off + 2) as usize;
            if len < 4 || off + len > p.len() {
                self.errors.push(SimErr::BadTlv { tag });
                break;
            }
            v.push((tag, &p[off..off + len]));
            off += len;
        }
        v
    }

    fn uni_dev_info(&mut self, p: &[u8]) -> u32 {
        if p.len() < 4 {
            return self.fail("DEV_INFO short");
        }
        let (omac, band) = (p[0], p[1]);
        let tl = self.tlvs(p, 4);
        let Some((_, t)) = tl.iter().find(|(tag, _)| *tag == mcu::DEV_INFO_ACTIVE) else {
            return self.fail("DEV_INFO without ACTIVE tag");
        };
        if t.len() < 12 {
            self.errors.push(SimErr::BadTlv { tag: mcu::DEV_INFO_ACTIVE });
            return 22;
        }
        let mac: [u8; 6] = t[6..12].try_into().unwrap();
        if t[4] != 0 {
            self.dev = Some(DevState { omac_idx: omac, band_idx: band, mac });
        } else {
            self.dev = None;
            self.bss.clear();
            self.sta.clear();
        }
        0
    }

    fn uni_bss_info(&mut self, p: &[u8]) -> u32 {
        if p.len() < 4 {
            return self.fail("BSS_INFO short");
        }
        let bss_idx = p[0];
        let tl = self.tlvs(p, 4);
        for (tag, t) in tl {
            if tag == mcu::UNI_BSS_INFO_RLM && t.len() >= 16 {
                self.bss_chan = t[4];
                self.cur_chan = t[4];
            }
            if tag != mcu::UNI_BSS_INFO_BASIC {
                continue; // the others change nothing here
            }
            if t.len() < 32 {
                self.errors.push(SimErr::BadTlv { tag });
                return 22;
            }
            let (active, omac, band) = (t[4] != 0, t[5], t[7]);
            if active {
                match &self.dev {
                    Some(d) if d.omac_idx == omac && d.band_idx == band => {}
                    _ => return self.fail("BSS_INFO enable without a matching active DEV_INFO"),
                }
                let st = BssState { omac_idx: omac, band_idx: band, conn_type: le32(t, 8), conn_state: t[12], bmc_wlan_idx: le16(t, 20), sta_idx: le16(t, 26) };
                self.bss.insert(bss_idx, st);
            } else {
                self.bss.remove(&bss_idx);
                self.sta.retain(|_, s| s.bss_idx != bss_idx);
            }
        }
        0
    }

    fn uni_sta_rec(&mut self, p: &[u8]) -> u32 {
        if p.len() < 8 {
            return self.fail("STA_REC short");
        }
        let bss_idx = p[0];
        let wlan = p[1] as u16 | ((p[6] as u16) << 8);
        let tlv_num = le16(p, 2) as usize;
        if !self.bss.contains_key(&bss_idx) {
            return self.fail("STA_REC for a BSS that does not exist");
        }
        if wlan >= self.cfg.wtbl_size {
            return self.fail("STA_REC wlan_idx beyond the WTBL");
        }
        let tl = self.tlvs(p, 8);
        if tl.len() != tlv_num {
            return self.fail("STA_REC tlv_num does not match the TLVs");
        }
        let mut st = self.sta.get(&wlan).cloned();
        let mut remove = false;
        for (tag, t) in tl {
            match tag {
                mcu::STA_REC_BASIC => {
                    if t.len() < 20 {
                        self.errors.push(SimErr::BadTlv { tag });
                        return 22;
                    }
                    let conn_state = t[8];
                    let extra = le16(t, 18);
                    let mut s = st.take().unwrap_or(StaState { bss_idx, conn_type: 0, conn_state: 0, aid: 0, peer: [0; 6], state: 0, keys: Vec::new() });
                    if let Some(old) = self.sta.get(&wlan) {
                        if old.bss_idx != bss_idx {
                            return self.fail("STA_REC moves a station to another BSS");
                        }
                    }
                    // Linux creates a station as PORT_SECURE at once, marked as new.
                    if conn_state == mcu::CONN_STATE_PORT_SECURE && s.conn_state == mcu::CONN_STATE_DISCONNECT && extra & mcu::EXTRA_INFO_NEW == 0 {
                        return self.fail("PORT_SECURE before CONNECT");
                    }
                    if conn_state == mcu::CONN_STATE_DISCONNECT && extra & mcu::EXTRA_INFO_NEW == 0 {
                        remove = true;
                    }
                    s.bss_idx = bss_idx;
                    s.conn_type = le32(t, 4);
                    s.conn_state = conn_state;
                    s.aid = le16(t, 10);
                    s.peer = t[12..18].try_into().unwrap();
                    st = Some(s);
                }
                mcu::STA_REC_STATE => {
                    if t.len() < 12 {
                        self.errors.push(SimErr::BadTlv { tag });
                        return 22;
                    }
                    let Some(s) = st.as_mut() else { return self.fail("STA_REC state without a station record") };
                    s.state = t[8];
                }
                // The group station of the BSS has no BASIC record: its table entry makes it.
                mcu::STA_REC_WTBL if t.len() >= 23 && t[5] == mcu::WTBL_RESET_AND_SET && self.bss.get(&bss_idx).map(|b| b.bmc_wlan_idx) == Some(wlan) => {
                    st = Some(StaState { bss_idx, conn_type: mcu::CONNECTION_INFRA_BC, conn_state: mcu::CONN_STATE_CONNECT, aid: 0, peer: t[16..22].try_into().unwrap(), state: 0, keys: Vec::new() });
                }
                mcu::STA_REC_KEY_V2 => {
                    // struct sta_rec_sec: add, n_cipher, rsv[2], key[2] {cipher_id, cipher_len, key_id, key_len, key[32]}
                    if t.len() < 8 {
                        self.errors.push(SimErr::BadTlv { tag });
                        return 22;
                    }
                    let Some(s) = st.as_mut() else { return self.fail("key install without a station record") };
                    if s.conn_state == mcu::CONN_STATE_DISCONNECT {
                        return self.fail("key install on a disconnected station");
                    }
                    // `enum set_key_cmd`: SET_KEY is 0, DISABLE_KEY 1.
                    let (add, n) = (t[4] == 0, t[5] as usize);
                    if n > 2 || t.len() < 8 + n * 36 {
                        self.errors.push(SimErr::BadTlv { tag });
                        return 22;
                    }
                    for i in 0..n {
                        let k = &t[8 + i * 36..8 + (i + 1) * 36];
                        let (cipher_id, key_id, key_len) = (k[0], k[2], k[3] as usize);
                        if key_len > 32 {
                            return self.fail("key longer than 32 bytes");
                        }
                        s.keys.retain(|x| !(x.key_id == key_id && x.cipher_id == cipher_id));
                        if add {
                            s.keys.push(KeyRec { cipher_id, key_id, key: k[4..4 + key_len].to_vec() });
                        }
                    }
                }
                _ => {}
            }
        }
        if remove {
            self.sta.remove(&wlan);
        } else if let Some(s) = st {
            self.sta.insert(wlan, s);
        }
        0
    }

    fn uni_roc(&mut self, p: &[u8]) -> u32 {
        let tl = self.tlvs(p, 4);
        let Some((tag, t)) = tl.into_iter().next() else { return self.fail("ROC without a TLV") };
        match tag {
            mcu::UNI_ROC_ACQUIRE => {
                if t.len() < 24 {
                    self.errors.push(SimErr::BadTlv { tag });
                    return 22;
                }
                let (bss, token, chan, band, reqtype) = (t[4], t[5], t[6], t[8], t[15]);
                let dur = le32(t, 16);
                if !self.bss.contains_key(&bss) {
                    return self.fail("ROC for a BSS that does not exist");
                }
                if self.roc.is_some() {
                    return self.fail("ROC while another is held");
                }
                self.roc = Some(RocState { bss_idx: bss, token, chan, band, granted: false });
                if !self.faults.roc_never_granted {
                    let d = self.cfg.roc_grant_delay;
                    self.schedule(d, Act::RocGrant { bss, token, chan, reqtype, interval: dur });
                }
                0
            }
            mcu::UNI_ROC_ABORT => {
                if t.len() < 6 {
                    self.errors.push(SimErr::BadTlv { tag });
                    return 22;
                }
                match &self.roc {
                    Some(r) if r.bss_idx == t[4] && r.token == t[5] => {
                        self.roc = None;
                        self.timers.retain(|x| !matches!(x.act, Act::RocGrant { .. }));
                        self.cur_chan = self.bss_chan;
                        0
                    }
                    _ => self.fail("ROC abort without a matching ROC"),
                }
            }
            _ => 0,
        }
    }

    fn hw_scan(&mut self, p: &[u8]) -> u32 {
        if p.len() < 224 {
            self.errors.push(SimErr::BadTlv { tag: 0 });
            return 22;
        }
        let (seq_num, bss_idx, version) = (p[0], p[1], p[7]);
        if !self.bss.contains_key(&bss_idx) {
            return self.fail("HW_SCAN for a BSS that does not exist");
        }
        if self.scan_busy {
            return self.fail("HW_SCAN while a scan runs");
        }
        let channel_type = p[158];
        let n = (p[159] as usize).min(32);
        let mut chans: Vec<(u8, u8)> = (0..n).map(|i| (p[160 + i * 2], p[161 + i * 2])).collect();
        if version > 0 && p.len() >= 830 + 64 {
            let en = (p[826] as usize).min(32);
            for i in 0..en {
                chans.push((p[830 + i * 2], p[831 + i * 2]));
            }
        }
        if channel_type != 4 {
            // 0 full, 1 2.4 GHz, 2 5 GHz, 3 social: hardware's own list; we hop
            // the 2.4 GHz channels and the common 5 GHz ones.
            let mut all: Vec<(u8, u8)> = (1..=13).map(|c| (1, c)).collect();
            all.extend([36u8, 40, 44, 48, 52, 56, 60, 64, 100, 104, 108, 112, 116, 120, 124, 128, 132, 136, 140, 144, 149, 153, 157, 161, 165].iter().map(|&c| (2, c)));
            chans = all
                .into_iter()
                .filter(|(b, c)| match channel_type {
                    1 => *b == 1,
                    2 => *b == 2,
                    3 => *b == 1 && matches!(c, 1 | 6 | 11),
                    _ => true,
                })
                .collect();
        }
        if chans.is_empty() {
            return self.fail("HW_SCAN with no channels");
        }
        self.scan_busy = true;
        let d = self.cfg.scan_dwell;
        self.schedule(d, Act::Scan(ScanJob { seq_num, chans, next: 0 }));
        0
    }
}

/// The `MCU_UNI_EVENT_ROC` grant, as `mt7921_mcu_uni_roc_event` reads it.
pub fn roc_grant_event(bss: u8, token: u8, chan: u8, reqtype: u8, interval_ms: u32) -> Vec<u8> {
    let mut p = alloc::vec![0u8; 4 + 24];
    // 4 bytes of event header, then struct mt7921_roc_grant_tlv
    p[4..6].copy_from_slice(&mcu::UNI_EVENT_ROC_GRANT.to_le_bytes());
    p[6..8].copy_from_slice(&24u16.to_le_bytes());
    p[8] = bss;
    p[9] = token;
    p[10] = 0; // status: success
    p[11] = chan;
    p[17] = reqtype;
    p[20..24].copy_from_slice(&interval_ms.to_le_bytes());
    mk_event(mcu::event::UNI_ROC, 0, mcu::MCU_UNI_CMD_UNSOLICITED_EVENT, 0, 0, &p)
}

// ---- Mmio ---------------------------------------------------------------------------------

impl<M: DmaMem> Sim<M> {
    /// BAR0 offset -> chip address, `None` outside the remapped space.
    fn to_chip(&self, bus: u32) -> Option<u32> {
        if (reg::HIF_REMAP_BASE_L1..reg::HIF_REMAP_BASE_L1 + 0x10000).contains(&bus) {
            return Some((self.l1 << 16) | (bus - reg::HIF_REMAP_BASE_L1));
        }
        for &(phys, maps, size) in FIXED_MAP {
            if bus >= maps && bus < maps + size {
                return Some(phys + (bus - maps));
            }
        }
        if bus < 0x100000 {
            return Some(bus);
        }
        None
    }

    fn wfdma_rd(&mut self, ofs: u32) -> u32 {
        match ofs {
            reg::HOST_INT_STA => self.int_sta,
            reg::HOST_INT_ENA => self.int_ena,
            reg::GLO_CFG => self.glo_cfg & !(reg::GLO_CFG_TX_DMA_BUSY | reg::GLO_CFG_RX_DMA_BUSY),
            o if (reg::TX_RING_BASE..reg::TX_RING_BASE + N_TXQ as u32 * reg::RING_SIZE).contains(&o) => {
                let r = self.tx[((o - reg::TX_RING_BASE) / reg::RING_SIZE) as usize];
                ring_field(&r, o & 0xf)
            }
            o if (reg::RX_RING_BASE..reg::RX_RING_BASE + N_RXQ as u32 * reg::RING_SIZE).contains(&o) => {
                let r = self.rx[((o - reg::RX_RING_BASE) / reg::RING_SIZE) as usize];
                ring_field(&r, o & 0xf)
            }
            o => *self.regs.get(&(reg::WFDMA0_CHIP + o)).unwrap_or(&0),
        }
    }

    fn wfdma_wr(&mut self, ofs: u32, v: u32) {
        match ofs {
            reg::HOST_INT_STA => self.int_sta &= !v, // write one to clear
            reg::HOST_INT_ENA => self.int_ena = v,
            reg::GLO_CFG => {
                self.glo_cfg = v;
                self.service();
            }
            reg::RST_DTX_PTR => {
                for q in 0..N_TXQ {
                    if v & (1 << q.min(31)) != 0 {
                        self.tx[q].cidx = 0;
                        self.tx[q].didx = 0;
                    }
                }
            }
            reg::RST_DRX_PTR => {
                for q in 0..N_RXQ {
                    if v & (1 << q) != 0 {
                        self.rx[q].cidx = 0;
                        self.rx[q].didx = 0;
                    }
                }
            }
            o if (reg::TX_RING_BASE..reg::TX_RING_BASE + N_TXQ as u32 * reg::RING_SIZE).contains(&o) => {
                let q = ((o - reg::TX_RING_BASE) / reg::RING_SIZE) as usize;
                if ring_set(&mut self.tx[q], o & 0xf, v, q) {
                    self.errors.push(SimErr::BadRing { q });
                } else if o & 0xf == 8 {
                    if self.glo_cfg & reg::GLO_CFG_TX_DMA_EN == 0 && self.tx[q].cidx != self.tx[q].didx {
                        self.errors.push(SimErr::DmaOff { q });
                    }
                    self.service();
                }
            }
            o if (reg::RX_RING_BASE..reg::RX_RING_BASE + N_RXQ as u32 * reg::RING_SIZE).contains(&o) => {
                let q = ((o - reg::RX_RING_BASE) / reg::RING_SIZE) as usize;
                if ring_set(&mut self.rx[q], o & 0xf, v, q) {
                    self.errors.push(SimErr::BadRing { q });
                } else if o & 0xf == 8 {
                    self.deliver();
                }
            }
            o => {
                self.regs.insert(reg::WFDMA0_CHIP + o, v);
            }
        }
    }
}

fn ring_field(r: &Ring, f: u32) -> u32 {
    match f {
        0 => r.base,
        4 => r.cnt,
        8 => r.cidx,
        0xc => r.didx,
        _ => 0,
    }
}

/// True on an invalid write (index out of range).
fn ring_set(r: &mut Ring, f: u32, v: u32, _q: usize) -> bool {
    match f {
        0 => r.base = v,
        4 => r.cnt = v,
        8 => {
            if r.cnt != 0 && v >= r.cnt {
                return true;
            }
            r.cidx = v;
        }
        0xc => {} // DIDX is read-only
        _ => {}
    }
    false
}

impl<M: DmaMem> Mmio for Sim<M> {
    fn rr(&mut self, addr: u32) -> u32 {
        self.now += 1;
        self.run_timers();
        if self.faults.slow_fwdl && self.now % 16 == 0 {
            self.consume_tx(TXQ_FWDL, 1);
        }
        let Some(chip) = self.to_chip(addr) else {
            self.errors.push(SimErr::BadRegAddr { addr, write: false });
            return 0xffff_ffff;
        };
        if (reg::WFDMA0_CHIP..reg::WFDMA0_CHIP + reg::WFDMA0_SIZE).contains(&chip) {
            return self.wfdma_rd(chip - reg::WFDMA0_CHIP);
        }
        match chip {
            reg::HIF_REMAP_L1 => self.l1,
            reg::HW_CHIPID => CHIP_ID,
            reg::HW_REV => CHIP_REV,
            reg::HW_BOUND => self.cfg.hw_bound,
            reg::CONN_ON_LPCTL => {
                if self.drv_own {
                    0
                } else {
                    reg::LPCR_HOST_OWN_SYNC
                }
            }
            reg::TOP_LPCR_HOST_BAND0 => {
                if self.drv_own {
                    reg::TOP_LPCR_HOST_DRV_OWN
                } else {
                    reg::TOP_LPCR_HOST_FW_OWN
                }
            }
            reg::CONN_ON_MISC => reg::TOP_MISC2_FW_PWR_ON | if self.n9_rdy { reg::TOP_MISC2_FW_N9_ON } else { 0 },
            reg::WFSYS_SW_RST_B => self.wfsys_rst,
            c => *self.regs.get(&c).unwrap_or(&0),
        }
    }

    fn wr(&mut self, addr: u32, val: u32) {
        let Some(chip) = self.to_chip(addr) else {
            self.errors.push(SimErr::BadRegAddr { addr, write: true });
            return;
        };
        if (reg::WFDMA0_CHIP..reg::WFDMA0_CHIP + reg::WFDMA0_SIZE).contains(&chip) {
            self.wfdma_wr(chip - reg::WFDMA0_CHIP, val);
            return;
        }
        match chip {
            reg::HIF_REMAP_L1 => self.l1 = val & 0xffff,
            reg::HW_CHIPID | reg::HW_REV | reg::HW_BOUND => {}
            reg::CONN_ON_LPCTL => {
                if val & reg::LPCR_HOST_CLR_OWN != 0 {
                    self.drv_own = true;
                }
                if val & reg::LPCR_HOST_SET_OWN != 0 {
                    self.drv_own = false;
                }
            }
            reg::TOP_LPCR_HOST_BAND0 => {
                if val & reg::TOP_LPCR_HOST_DRV_OWN != 0 {
                    self.drv_own = true;
                }
                if val & reg::TOP_LPCR_HOST_FW_OWN != 0 {
                    self.drv_own = false;
                }
            }
            reg::WFSYS_SW_RST_B => {
                // Clearing the bit holds the subsystem in reset; setting it
                // releases it and the ROM comes back with INIT_DONE.
                if val & reg::WFSYS_SW_RST_B_BIT == 0 {
                    self.reset_fw();
                    self.wfsys_rst = 0;
                } else {
                    self.wfsys_rst = reg::WFSYS_SW_RST_B_BIT | reg::WFSYS_SW_INIT_DONE;
                }
            }
            c => {
                self.regs.insert(c, val);
            }
        }
    }
}
