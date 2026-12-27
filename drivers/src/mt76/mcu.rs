// SPDX-License-Identifier: BSD-3-Clause-Clear
//! MT7921 (connac2) MCU message layer: command ids, the MCU and UNI TX
//! descriptors, sequence numbers, RX event parsing and response matching, and
//! the payload builders for the commands the bring-up and connect paths send.
//! Hardware independent and host tested (drivers/mt7921-tests).
//!
//! Translated from Linux's drivers/net/wireless/mediatek/mt76/
//! mt76_connac_mcu.{h,c} (`MCU_*_CMD` macros, `struct mt76_connac2_mcu_txd`,
//! `mt76_connac2_mcu_uni_txd`, `mt76_connac2_mcu_rxd`,
//! `mt76_connac2_mcu_fill_message`, `mt76_connac_mcu_init_download`,
//! `_patch_sem_ctrl`, `_start_patch`, `_start_firmware`,
//! `_uni_add_dev`, `_sta_basic_tlv`, `_set_channel_domain`),
//! mt76_connac2_mac.h (TXD0/TXD1 fields) and mt7921/mcu.{c,h}
//! (`mt7921_mcu_parse_response`, `mt7921_mcu_rx_event`, `mt7921_mcu_set_roc`,
//! `mt7921_mcu_abort_roc`, `mt7921_mcu_uni_roc_event`,
//! `mt7921_mcu_get_nic_capability`, `mt7921_mcu_fw_log_2_host`).
//!
//! Copyright (C) MediaTek Inc., Lorenzo Bianconi. Licensed under the Clear BSD
//! License (BSD-3-Clause-Clear): the full notice, conditions and disclaimer
//! are in drivers/src/mt76/LICENSE.mt76 and apply to this file.
//!
//! The HE TLVs of STA_REC and BSS_INFO are in `wifi_he.rs`. The 802.11
//! TXD is in `sta.rs`. Not covered: the rate power limits, scheduled scans and
//! power save.

use alloc::vec::Vec;

// ---- command id field (`__MCU_CMD_FIELD_*`) -------------------------------

pub const CMD_FIELD_ID: u32 = 0x0000_00ff;
pub const CMD_FIELD_EXT_ID_SHIFT: u32 = 8;
pub const CMD_FIELD_EXT_ID: u32 = 0x0000_ff00;
pub const CMD_FIELD_QUERY: u32 = 1 << 16;
pub const CMD_FIELD_UNI: u32 = 1 << 17;
pub const CMD_FIELD_CE: u32 = 1 << 18;
pub const CMD_FIELD_WA: u32 = 1 << 19;
pub const CMD_FIELD_WM: u32 = 1 << 20;

/// `MCU_CMD_*` ids (plain commands, firmware download).
pub mod cmd {
    pub const TARGET_ADDRESS_LEN_REQ: u32 = 0x01;
    pub const FW_START_REQ: u32 = 0x02;
    pub const INIT_ACCESS_REG: u32 = 0x03;
    pub const NIC_POWER_CTRL: u32 = 0x04;
    pub const PATCH_START_REQ: u32 = 0x05;
    pub const PATCH_FINISH_REQ: u32 = 0x07;
    pub const PATCH_SEM_CONTROL: u32 = 0x10;
    pub const CB_PATCH_SEM_CONTROL: u32 = 0x30;
    pub const CB_PATCH_START_REQ: u32 = 0x31;
    pub const CB_PATCH_FINISH_REQ: u32 = 0x32;
    pub const WA_PARAM: u32 = 0xc4;
    pub const EXT_CID: u32 = 0xed;
    pub const FW_SCATTER: u32 = 0xee;
    pub const RESTART_DL_REQ: u32 = 0xef;
}

/// `MCU_EXT_CMD_*` ids (carried under `MCU_CMD_EXT_CID`).
pub mod ext {
    pub const EFUSE_ACCESS: u32 = 0x01;
    pub const RF_REG_ACCESS: u32 = 0x02;
    pub const RF_TEST: u32 = 0x04;
    pub const RADIO_ON_OFF_CTRL: u32 = 0x05;
    pub const PM_STATE_CTRL: u32 = 0x07;
    pub const CHANNEL_SWITCH: u32 = 0x08;
    pub const SET_TX_POWER_CTRL: u32 = 0x11;
    pub const FW_LOG_2_HOST: u32 = 0x13;
    pub const TXBF_ACTION: u32 = 0x1e;
    pub const EFUSE_BUFFER_MODE: u32 = 0x21;
    pub const THERMAL_PROT: u32 = 0x23;
    pub const STA_REC_UPDATE: u32 = 0x25;
    pub const BSS_INFO_UPDATE: u32 = 0x26;
    pub const EDCA_UPDATE: u32 = 0x27;
    pub const DEV_INFO_UPDATE: u32 = 0x2a;
    pub const THERMAL_CTRL: u32 = 0x2c;
    pub const WTBL_UPDATE: u32 = 0x32;
    pub const SET_DRR_CTRL: u32 = 0x36;
    pub const SET_RDD_CTRL: u32 = 0x3a;
    pub const ATE_CTRL: u32 = 0x3d;
    pub const PROTECT_CTRL: u32 = 0x3e;
    pub const DBDC_CTRL: u32 = 0x45;
    pub const MAC_INIT_CTRL: u32 = 0x46;
    pub const RX_HDR_TRANS: u32 = 0x47;
    pub const MUAR_UPDATE: u32 = 0x48;
    pub const BCN_OFFLOAD: u32 = 0x49;
    pub const RX_AIRTIME_CTRL: u32 = 0x4a;
    pub const SET_RX_PATH: u32 = 0x4e;
    pub const EFUSE_FREE_BLOCK: u32 = 0x4f;
    pub const TX_POWER_FEATURE_CTRL: u32 = 0x58;
    pub const GET_MIB_INFO: u32 = 0x5a;
    pub const CAL_CACHE: u32 = 0x67;
    pub const RED_ENABLE: u32 = 0x68;
    pub const CP_SUPPORT: u32 = 0x75;
    pub const SET_RADAR_TH: u32 = 0x7c;
    pub const SET_RDD_PATTERN: u32 = 0x7d;
    pub const MWDS_SUPPORT: u32 = 0x80;
    pub const SET_SER_TRIGGER: u32 = 0x81;
    pub const TWT_AGRT_UPDATE: u32 = 0x94;
    pub const FW_DBG_CTRL: u32 = 0x95;
    pub const OFFCH_SCAN_CTRL: u32 = 0x9a;
    pub const SET_RDD_TH: u32 = 0x9d;
    pub const MURU_CTRL: u32 = 0x9f;
    pub const SET_SPR: u32 = 0xa8;
    pub const PHY_STAT_INFO: u32 = 0xad;
    pub const WF_RF_PIN_CTRL: u32 = 0xbd;
}

/// `MCU_CE_CMD_*` ids (offloaded commands).
pub mod ce {
    pub const TEST_CTRL: u32 = 0x01;
    pub const START_HW_SCAN: u32 = 0x03;
    pub const SET_PS_PROFILE: u32 = 0x05;
    pub const SET_RX_FILTER: u32 = 0x0a;
    pub const SET_CHAN_DOMAIN: u32 = 0x0f;
    pub const SET_BSS_CONNECTED: u32 = 0x16;
    pub const SET_BSS_ABORT: u32 = 0x17;
    pub const CANCEL_HW_SCAN: u32 = 0x1b;
    pub const SET_ROC: u32 = 0x1c;
    pub const SET_EDCA_PARMS: u32 = 0x1d;
    pub const SET_P2P_OPPPS: u32 = 0x33;
    pub const SET_CLC: u32 = 0x5c;
    pub const SET_RATE_TX_POWER: u32 = 0x5d;
    pub const SCHED_SCAN_ENABLE: u32 = 0x61;
    pub const SCHED_SCAN_REQ: u32 = 0x62;
    pub const GET_NIC_CAPAB: u32 = 0x8a;
    pub const RSSI_MONITOR: u32 = 0xa1;
    pub const SET_MU_EDCA_PARMS: u32 = 0xb0;
    pub const REG_WRITE: u32 = 0xc0;
    pub const REG_READ: u32 = 0xc0;
    pub const CHIP_CONFIG: u32 = 0xca;
    pub const FWLOG_2_HOST: u32 = 0xc5;
    pub const GET_WTBL: u32 = 0xcd;
    pub const GET_TXPWR: u32 = 0xd0;
    pub const SET_REGD_CH: u32 = 0xd1;
}

/// `MCU_UNI_CMD_*` ids (unified commands).
pub mod uni {
    pub const DEV_INFO_UPDATE: u32 = 0x01;
    pub const BSS_INFO_UPDATE: u32 = 0x02;
    pub const STA_REC_UPDATE: u32 = 0x03;
    pub const EDCA_UPDATE: u32 = 0x04;
    pub const SUSPEND: u32 = 0x05;
    pub const OFFLOAD: u32 = 0x06;
    pub const HIF_CTRL: u32 = 0x07;
    pub const BAND_CONFIG: u32 = 0x08;
    pub const REPT_MUAR: u32 = 0x09;
    pub const WSYS_CONFIG: u32 = 0x0b;
    pub const REG_ACCESS: u32 = 0x0d;
    pub const CHIP_CONFIG: u32 = 0x0e;
    pub const POWER_CTRL: u32 = 0x0f;
    pub const RX_HDR_TRANS: u32 = 0x12;
    pub const SER: u32 = 0x13;
    pub const TWT: u32 = 0x14;
    pub const SET_DOMAIN_INFO: u32 = 0x15;
    pub const SCAN_REQ: u32 = 0x16;
    pub const RDD_CTRL: u32 = 0x19;
    pub const GET_MIB_INFO: u32 = 0x22;
    pub const GET_STAT_INFO: u32 = 0x23;
    pub const SNIFFER: u32 = 0x24;
    pub const SR: u32 = 0x25;
    pub const ROC: u32 = 0x27;
    pub const SET_DBDC_PARMS: u32 = 0x28;
    pub const TXPOWER: u32 = 0x2b;
    pub const SET_POWER_LIMIT: u32 = 0x2c;
    pub const EFUSE_CTRL: u32 = 0x2d;
    pub const RA: u32 = 0x2f;
    pub const MURU: u32 = 0x31;
    pub const BF: u32 = 0x33;
    pub const CHANNEL_SWITCH: u32 = 0x34;
    pub const THERMAL: u32 = 0x35;
    pub const VOW: u32 = 0x37;
    pub const FIXED_RATE_TABLE: u32 = 0x40;
    pub const RSSI_MONITOR: u32 = 0x41;
    pub const PER_STA_INFO: u32 = 0x6d;
    pub const ALL_STA_INFO: u32 = 0x6e;
    pub const ASSERT_DUMP: u32 = 0x6f;
    pub const RADIO_STATUS: u32 = 0x80;
}

/// `MCU_CMD(_t)`.
pub const fn mcu_cmd(id: u32) -> u32 {
    id & CMD_FIELD_ID
}
/// `MCU_EXT_CMD(_t)`.
pub const fn mcu_ext_cmd(id: u32) -> u32 {
    mcu_cmd(cmd::EXT_CID) | ((id << CMD_FIELD_EXT_ID_SHIFT) & CMD_FIELD_EXT_ID)
}
/// `MCU_EXT_QUERY(_t)`.
pub const fn mcu_ext_query(id: u32) -> u32 {
    mcu_ext_cmd(id) | CMD_FIELD_QUERY
}
/// `MCU_UNI_CMD(_t)`.
pub const fn mcu_uni_cmd(id: u32) -> u32 {
    CMD_FIELD_UNI | (id & CMD_FIELD_ID)
}
/// `MCU_UNI_QUERY(_t)`.
pub const fn mcu_uni_query(id: u32) -> u32 {
    CMD_FIELD_UNI | CMD_FIELD_QUERY | (id & CMD_FIELD_ID)
}
/// `MCU_CE_CMD(_t)`.
pub const fn mcu_ce_cmd(id: u32) -> u32 {
    CMD_FIELD_CE | (id & CMD_FIELD_ID)
}
/// `MCU_CE_QUERY(_t)`.
pub const fn mcu_ce_query(id: u32) -> u32 {
    mcu_ce_cmd(id) | CMD_FIELD_QUERY
}
/// `MCU_WA_CMD(_t)`.
pub const fn mcu_wa_cmd(id: u32) -> u32 {
    mcu_cmd(id) | CMD_FIELD_WA
}

// ---- TX descriptors -------------------------------------------------------

/// `sizeof(txd[8])`: the hardware descriptor at the front of both layouts.
pub const TXD_HW_LEN: usize = 32;
/// `sizeof(struct mt76_connac2_mcu_txd)`.
pub const MCU_TXD_LEN: usize = 64;
/// `sizeof(struct mt76_connac2_mcu_uni_txd)`.
pub const UNI_TXD_LEN: usize = 48;

pub const MCU_PKT_ID: u8 = 0xa0;
/// `MCU_PQ_ID(p, q)`.
pub const fn mcu_pq_id(p: u16, q: u16) -> u16 {
    (p << 15) | (q << 10)
}

pub const MT_TX_TYPE_CMD: u32 = 2;
pub const MT_HDR_FORMAT_CMD: u32 = 1;
pub const MT_TX_MCU_PORT_RX_Q0: u32 = 0x20;
pub const MT_TX_MCU_PORT_RX_FWDL: u32 = 0x3e;
pub const MT_TX_PORT_IDX_MCU: u16 = 1;

pub const MT_TXD1_LONG_FORMAT: u32 = 1 << 31;

pub const MCU_Q_QUERY: u8 = 0;
pub const MCU_Q_SET: u8 = 1;
pub const MCU_Q_NA: u8 = 3;

pub const MCU_S2D_H2N: u8 = 0;
pub const MCU_S2D_C2N: u8 = 1;
pub const MCU_S2D_H2C: u8 = 2;

pub const MCU_CMD_ACK: u8 = 1 << 0;
pub const MCU_CMD_UNI: u8 = 1 << 1;
pub const MCU_CMD_SET: u8 = 1 << 2;
/// `MCU_CMD_UNI_EXT_ACK`: the option byte of every UNI command.
pub const MCU_CMD_UNI_EXT_ACK: u8 = MCU_CMD_ACK | MCU_CMD_UNI | MCU_CMD_SET;

/// Sequence numbers: `++msg_seq & 0xf`, 0 skipped (0 means "unsolicited").
#[derive(Default, Clone, Copy, Debug)]
pub struct McuSeq {
    msg_seq: u8,
}

impl McuSeq {
    pub const fn new() -> Self {
        McuSeq { msg_seq: 0 }
    }
    /// Next sequence number, 1..=15.
    pub fn next(&mut self) -> u8 {
        self.msg_seq = self.msg_seq.wrapping_add(1);
        let mut seq = self.msg_seq & 0xf;
        if seq == 0 {
            self.msg_seq = self.msg_seq.wrapping_add(1);
            seq = self.msg_seq & 0xf;
        }
        seq
    }
}

/// `mt76_connac2_mcu_fill_message`: the bytes to put on the MCU ring for `cmd`
/// with `payload`, and the sequence number to wait for. `FW_SCATTER` is sent
/// raw (no TXD) but still consumes a sequence number.
pub fn fill_message(seq: &mut McuSeq, cmd: u32, payload: &[u8]) -> (Vec<u8>, u8) {
    let s = seq.next();
    let mcu_cmd_id = (cmd & CMD_FIELD_ID) as u8;
    if cmd == mcu_cmd(self::cmd::FW_SCATTER) {
        return (payload.to_vec(), s);
    }
    let uni_fmt = cmd & CMD_FIELD_UNI != 0;
    let txd_len = if uni_fmt { UNI_TXD_LEN } else { MCU_TXD_LEN };
    let total = txd_len + payload.len();
    let mut b = alloc::vec![0u8; total];

    let d0 = (total as u32 & 0xffff) | (MT_TX_TYPE_CMD << 23) | (MT_TX_MCU_PORT_RX_Q0 << 25);
    let d1 = MT_TXD1_LONG_FORMAT | (MT_HDR_FORMAT_CMD << 16);
    b[0..4].copy_from_slice(&d0.to_le_bytes());
    b[4..8].copy_from_slice(&d1.to_le_bytes());
    let len = (total - TXD_HW_LEN) as u16;

    if uni_fmt {
        b[32..34].copy_from_slice(&len.to_le_bytes());
        b[34..36].copy_from_slice(&(mcu_cmd_id as u16).to_le_bytes());
        // 36 rsv
        b[37] = MCU_PKT_ID;
        // 38 frag_n
        b[39] = s;
        // 40..42 checksum
        b[42] = MCU_S2D_H2N;
        b[43] = MCU_CMD_UNI_EXT_ACK;
    } else {
        let ext_cid = ((cmd & CMD_FIELD_EXT_ID) >> CMD_FIELD_EXT_ID_SHIFT) as u8;
        b[32..34].copy_from_slice(&len.to_le_bytes());
        b[34..36].copy_from_slice(&mcu_pq_id(MT_TX_PORT_IDX_MCU, MT_TX_MCU_PORT_RX_Q0 as u16).to_le_bytes());
        b[36] = mcu_cmd_id;
        b[37] = MCU_PKT_ID;
        b[39] = s;
        // 40 uc_d2b0_rev
        b[41] = ext_cid;
        if ext_cid != 0 || cmd & CMD_FIELD_CE != 0 {
            b[38] = if cmd & CMD_FIELD_QUERY != 0 { MCU_Q_QUERY } else { MCU_Q_SET };
            b[43] = (ext_cid != 0) as u8;
        } else {
            b[38] = MCU_Q_NA;
        }
        b[42] = if cmd & CMD_FIELD_WA != 0 { MCU_S2D_H2C } else { MCU_S2D_H2N };
    }
    b[txd_len..].copy_from_slice(payload);
    (b, s)
}

// ---- RX events ------------------------------------------------------------

/// `sizeof(struct mt76_connac2_mcu_rxd)`: 6 hardware dwords + the header.
pub const MCU_RXD_LEN: usize = 36;

pub mod event {
    pub const TARGET_ADDRESS_LEN: u8 = 0x01;
    pub const FW_START: u8 = 0x01;
    pub const GENERIC: u8 = 0x01;
    pub const ACCESS_REG: u8 = 0x02;
    pub const MT_PATCH_SEM: u8 = 0x04;
    pub const REG_ACCESS: u8 = 0x05;
    pub const LP_INFO: u8 = 0x07;
    pub const SCAN_DONE: u8 = 0x0d;
    pub const TX_DONE: u8 = 0x0f;
    pub const ROC: u8 = 0x10;
    pub const BSS_ABSENCE: u8 = 0x11;
    pub const BSS_BEACON_LOSS: u8 = 0x13;
    pub const CH_PRIVILEGE: u8 = 0x18;
    pub const SCHED_SCAN_DONE: u8 = 0x23;
    pub const DBG_MSG: u8 = 0x27;
    pub const RSSI_NOTIFY: u8 = 0x96;
    pub const TXPWR: u8 = 0xd0;
    pub const EXT: u8 = 0xed;
    pub const RESTART_DL: u8 = 0xef;
    pub const COREDUMP: u8 = 0xf0;

    pub const EXT_RATE_REPORT: u8 = 0x87;

    /// `MCU_UNI_EVENT_*` (carried with `MCU_UNI_CMD_EVENT` in the option).
    pub const UNI_RESULT: u8 = 0x01;
    pub const UNI_HIF_CTRL: u8 = 0x03;
    pub const UNI_FW_LOG_2_HOST: u8 = 0x04;
    pub const UNI_ACCESS_REG: u8 = 0x06;
    pub const UNI_COREDUMP: u8 = 0x0a;
    pub const UNI_BSS_BEACON_LOSS: u8 = 0x0c;
    pub const UNI_PS_SYNC: u8 = 0x0d;
    pub const UNI_SCAN_DONE: u8 = 0x0e;
    pub const UNI_ROC: u8 = 0x27;
    pub const UNI_NIC_CAPAB: u8 = 0x43;
}

pub const MCU_UNI_CMD_EVENT: u8 = 1 << 1;
pub const MCU_UNI_CMD_UNSOLICITED_EVENT: u8 = 1 << 2;

/// The header of an MCU event (`struct mt76_connac2_mcu_rxd_hdr`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct McuRxd {
    pub len: u16,
    pub pkt_type_id: u16,
    pub eid: u8,
    pub seq: u8,
    pub option: u8,
    pub ext_eid: u8,
    pub s2d_index: u8,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum McuErr {
    /// Buffer shorter than the structure being read.
    Short,
    /// `-EAGAIN`: not the answer to this request, keep waiting.
    Again,
    /// `-ETIMEDOUT`: no event arrived (the caller resets the device).
    Timeout,
}

impl McuRxd {
    pub fn parse(b: &[u8]) -> Result<McuRxd, McuErr> {
        if b.len() < MCU_RXD_LEN {
            return Err(McuErr::Short);
        }
        Ok(McuRxd {
            len: u16::from_le_bytes([b[24], b[25]]),
            pkt_type_id: u16::from_le_bytes([b[26], b[27]]),
            eid: b[28],
            seq: b[29],
            option: b[30],
            ext_eid: b[32],
            s2d_index: b[35],
        })
    }
}

/// Where `mt7921_mcu_rx_event` sends an event.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RxClass {
    /// Answer to a request: match it by sequence number.
    Response,
    /// `mt7921_mcu_rx_unsolicited_event` (scan, beacon loss, coredump, ...).
    Unsolicited,
    /// `mt7921_mcu_uni_rx_unsolicited_event` (the ROC grant).
    UniUnsolicited,
}

/// `mt7921_mcu_rx_event` routing.
pub fn classify_rx_event(r: &McuRxd) -> RxClass {
    if r.option & MCU_UNI_CMD_UNSOLICITED_EVENT != 0 {
        return RxClass::UniUnsolicited;
    }
    if r.eid == 0x6 {
        return RxClass::Response;
    }
    if r.ext_eid == event::EXT_RATE_REPORT
        || matches!(
            r.eid,
            event::BSS_BEACON_LOSS
                | event::SCHED_SCAN_DONE
                | event::RSSI_NOTIFY
                | event::SCAN_DONE
                | event::TX_DONE
                | event::DBG_MSG
                | event::COREDUMP
                | event::LP_INFO
        )
        || r.seq == 0
    {
        RxClass::Unsolicited
    } else {
        RxClass::Response
    }
}

/// A matched response: the `ret` Linux returns and the payload left after the
/// `skb_pull`s of `mt7921_mcu_parse_response`.
#[derive(Debug, PartialEq, Eq)]
pub struct Response<'a> {
    pub ret: i32,
    pub payload: &'a [u8],
}

/// `mt7921_mcu_parse_response`. `buf` is the event (from the RXD), `None` is a
/// timeout.
pub fn parse_response<'a>(cmd: u32, buf: Option<&'a [u8]>, seq: u8) -> Result<Response<'a>, McuErr> {
    let buf = buf.ok_or(McuErr::Timeout)?;
    let rxd = McuRxd::parse(buf)?;
    if seq != rxd.seq {
        return Err(McuErr::Again);
    }
    let id = cmd & CMD_FIELD_ID;
    let need = |n: usize| -> Result<&'a [u8], McuErr> {
        buf.get(n..).ok_or(McuErr::Short)
    };
    if cmd == mcu_cmd(self::cmd::PATCH_SEM_CONTROL) || cmd == mcu_cmd(self::cmd::PATCH_FINISH_REQ) {
        let p = need(MCU_RXD_LEN - 4)?;
        let ret = *p.first().ok_or(McuErr::Short)? as i32;
        Ok(Response { ret, payload: p })
    } else if cmd == mcu_ext_cmd(ext::THERMAL_CTRL) {
        let p = need(MCU_RXD_LEN + 4)?;
        let v = p.get(..4).ok_or(McuErr::Short)?;
        Ok(Response { ret: u32::from_le_bytes([v[0], v[1], v[2], v[3]]) as i32, payload: p })
    } else if cmd == mcu_uni_cmd(uni::DEV_INFO_UPDATE)
        || cmd == mcu_uni_cmd(uni::BSS_INFO_UPDATE)
        || cmd == mcu_uni_cmd(uni::STA_REC_UPDATE)
        || cmd == mcu_uni_cmd(uni::HIF_CTRL)
        || cmd == mcu_uni_cmd(uni::OFFLOAD)
        || cmd == mcu_uni_cmd(uni::SUSPEND)
    {
        let p = need(MCU_RXD_LEN)?;
        if p.len() < 8 {
            return Err(McuErr::Short);
        }
        let status = u32::from_le_bytes([p[4], p[5], p[6], p[7]]) as i32;
        // "skip invalid event": the uni event names the command it answers;
        // the wait goes on after one for another command.
        if p[0] as u32 != id {
            return Err(McuErr::Again);
        }
        Ok(Response { ret: status, payload: p })
    } else if cmd == mcu_ce_query(ce::REG_READ) {
        let p = need(MCU_RXD_LEN)?;
        if p.len() < 8 {
            return Err(McuErr::Short);
        }
        Ok(Response { ret: u32::from_le_bytes([p[4], p[5], p[6], p[7]]) as i32, payload: p })
    } else if cmd == mcu_ext_cmd(ext::WF_RF_PIN_CTRL) {
        let p = need(MCU_RXD_LEN)?;
        let r = *p.first().ok_or(McuErr::Short)? as i32;
        Ok(Response { ret: r, payload: p })
    } else {
        Ok(Response { ret: 0, payload: need(MCU_RXD_LEN)? })
    }
}

// ---- firmware download payloads ------------------------------------------

pub const MCU_PATCH_ADDRESS: u32 = 0x20_0000;
pub const PATCH_SEM_RELEASE: u32 = 0;
pub const PATCH_SEM_GET: u32 = 1;
/// `*skb->data` answers of `PATCH_SEM_CONTROL`.
pub const PATCH_NOT_DL_SEM_FAIL: i32 = 0;
pub const PATCH_IS_DL: i32 = 1;
pub const PATCH_NOT_DL_SEM_SUCCESS: i32 = 2;
pub const PATCH_REL_SEM_SUCCESS: i32 = 3;

pub const DL_MODE_ENCRYPT: u32 = 1 << 0;
pub const DL_MODE_KEY_IDX_SHIFT: u32 = 1;
pub const DL_MODE_KEY_IDX: u32 = 0b110;
pub const DL_MODE_RESET_SEC_IV: u32 = 1 << 3;
pub const DL_MODE_WORKING_PDA_CR4: u32 = 1 << 4;
pub const DL_MODE_VALID_RAM_ENTRY: u32 = 1 << 5;
pub const DL_CONFIG_ENCRY_MODE_SEL: u32 = 1 << 6;
pub const DL_MODE_NEED_RSP: u32 = 1 << 31;

pub const FW_START_OVERRIDE: u32 = 1 << 0;
pub const FW_START_WORKING_PDA_CR4: u32 = 1 << 2;
pub const FW_START_WORKING_PDA_DSP: u32 = 1 << 3;

fn le32s(v: &[u32]) -> Vec<u8> {
    let mut o = Vec::with_capacity(v.len() * 4);
    for x in v {
        o.extend_from_slice(&x.to_le_bytes());
    }
    o
}

/// `mt76_connac_mcu_start_firmware` payload (`FW_START_REQ`).
pub fn start_firmware(addr: u32, option: u32) -> Vec<u8> {
    le32s(&[option, addr])
}
/// `mt76_connac_mcu_patch_sem_ctrl` payload (`PATCH_SEM_CONTROL`).
pub fn patch_sem_ctrl(get: bool) -> Vec<u8> {
    le32s(&[if get { PATCH_SEM_GET } else { PATCH_SEM_RELEASE }])
}
/// `mt76_connac_mcu_start_patch` payload (`PATCH_FINISH_REQ`, check_crc 0).
pub fn start_patch() -> Vec<u8> {
    alloc::vec![0u8; 4]
}
/// `mt76_connac_mcu_init_download`: the command (connac2: the patch address
/// 0x200000 and the 0x900000 region start with `PATCH_START_REQ`, the rest use
/// `TARGET_ADDRESS_LEN_REQ`) and its payload.
pub fn init_download(addr: u32, len: u32, mode: u32) -> (u32, Vec<u8>) {
    let c = if addr == MCU_PATCH_ADDRESS || addr == 0x90_0000 {
        cmd::PATCH_START_REQ
    } else {
        cmd::TARGET_ADDRESS_LEN_REQ
    };
    (mcu_cmd(c), le32s(&[addr, len, mode]))
}

// ---- NIC capability -------------------------------------------------------

pub const MT_NIC_CAP_TX_RESOURCE: u32 = 0;
pub const MT_NIC_CAP_MAC_ADDR: u32 = 7;
pub const MT_NIC_CAP_PHY: u32 = 8;
pub const MT_NIC_CAP_6G: u32 = 0x18;
pub const MT_NIC_CAP_CHIP_CAP: u32 = 0x20;

/// What `mt7921_mcu_get_nic_capability` keeps.
#[derive(Default, Debug, PartialEq, Eq)]
pub struct NicCapab {
    pub mac_addr: Option<[u8; 6]>,
    pub has_6ghz: Option<bool>,
    pub chip_cap: Option<u64>,
    /// Raw `MT_NIC_CAP_PHY` element (parsed by the PHY-cap reader later).
    pub phy: Option<Vec<u8>>,
    pub n_elements: u16,
}

/// Parse the `GET_NIC_CAPAB` answer payload (after the RXD): a 4-byte header
/// `{n_element: le16, rsv[2]}` then `n_element` `{type: le32, len: le32,
/// data[len]}` elements. A truncated element ends the walk (as in Linux).
pub fn parse_nic_capab(p: &[u8]) -> Result<NicCapab, McuErr> {
    if p.len() < 4 {
        return Err(McuErr::Short);
    }
    let n = u16::from_le_bytes([p[0], p[1]]);
    let mut out = NicCapab { n_elements: n, ..Default::default() };
    let mut o = 4usize;
    for _ in 0..n {
        if p.len() < o + 8 {
            break;
        }
        let ty = u32::from_le_bytes([p[o], p[o + 1], p[o + 2], p[o + 3]]);
        let len = u32::from_le_bytes([p[o + 4], p[o + 5], p[o + 6], p[o + 7]]) as usize;
        o += 8;
        if p.len() < o + len {
            break;
        }
        let d = &p[o..o + len];
        match ty {
            MT_NIC_CAP_6G => out.has_6ghz = d.first().map(|&x| x != 0),
            MT_NIC_CAP_MAC_ADDR if len >= 6 => out.mac_addr = Some([d[0], d[1], d[2], d[3], d[4], d[5]]),
            MT_NIC_CAP_PHY => out.phy = Some(d.to_vec()),
            MT_NIC_CAP_CHIP_CAP if len >= 8 => {
                out.chip_cap = Some(u64::from_le_bytes([d[0], d[1], d[2], d[3], d[4], d[5], d[6], d[7]]))
            }
            _ => {}
        }
        o += len;
    }
    Ok(out)
}

/// `mt7921_mcu_fw_log_2_host` payload (`FWLOG_2_HOST`).
pub fn fw_log_2_host(ctrl: u8) -> Vec<u8> {
    alloc::vec![ctrl, 0, 0, 0]
}

// ---- UNI TLVs -------------------------------------------------------------

pub const UNI_BSS_INFO_BASIC: u16 = 0;
pub const DEV_INFO_ACTIVE: u16 = 0;

pub const STA_TYPE_STA: u32 = 1 << 0;
pub const STA_TYPE_AP: u32 = 1 << 1;
pub const STA_TYPE_BC: u32 = 1 << 5;
pub const NETWORK_INFRA: u32 = 1 << 16;
pub const CONNECTION_INFRA_STA: u32 = STA_TYPE_STA | NETWORK_INFRA;
pub const CONNECTION_INFRA_AP: u32 = STA_TYPE_AP | NETWORK_INFRA;
pub const CONNECTION_INFRA_BC: u32 = STA_TYPE_BC | NETWORK_INFRA;

pub const CONN_STATE_DISCONNECT: u8 = 0;
pub const CONN_STATE_CONNECT: u8 = 1;
pub const CONN_STATE_PORT_SECURE: u8 = 2;

pub const STA_REC_BASIC: u16 = 0;
pub const STA_REC_STATE: u16 = 7;
pub const EXTRA_INFO_VER: u16 = 1 << 0;
pub const EXTRA_INFO_NEW: u16 = 1 << 1;

/// `HW_BSSID_0` / `EXT_BSSID_START` (mt76_connac.h).
pub const HW_BSSID_0: u8 = 0;
pub const EXT_BSSID_START: u8 = 0x10;

fn tlv_hdr(v: &mut Vec<u8>, tag: u16, len: usize) {
    v.extend_from_slice(&tag.to_le_bytes());
    v.extend_from_slice(&(len as u16).to_le_bytes());
}

/// Per-interface identity the UNI device/BSS commands carry
/// (`struct mt76_vif_link`).
#[derive(Clone, Copy, Debug)]
pub struct VifLink {
    pub bss_idx: u8,
    pub omac_idx: u8,
    pub band_idx: u8,
    pub wmm_idx: u8,
    pub link_idx: u8,
}

/// `mt76_connac_mcu_uni_add_dev`, first message: `DEV_INFO_UPDATE` with the
/// ACTIVE tag (own MAC address). Station interface.
pub fn uni_dev_info(v: &VifLink, addr: &[u8; 6], enable: bool) -> Vec<u8> {
    let mut o = alloc::vec![v.omac_idx, v.band_idx, 0, 0];
    tlv_hdr(&mut o, DEV_INFO_ACTIVE, 12);
    o.push(enable as u8);
    o.push(v.link_idx);
    o.extend_from_slice(addr);
    o
}

/// `mt76_connac_mcu_uni_add_dev`, second message: `BSS_INFO_UPDATE` with the
/// BASIC tag (`struct mt76_connac_bss_basic_tlv`, 32 bytes), station interface.
/// `wcid_idx` is the interface's group station.
pub fn uni_bss_basic_sta(v: &VifLink, wcid_idx: u16, enable: bool) -> Vec<u8> {
    let mut o = alloc::vec![v.bss_idx, 0, 0, 0];
    tlv_hdr(&mut o, UNI_BSS_INFO_BASIC, 32);
    o.push(enable as u8);
    o.push(v.omac_idx);
    let idx = if v.omac_idx > EXT_BSSID_START { HW_BSSID_0 } else { v.omac_idx };
    o.push(idx);
    o.push(v.band_idx);
    o.extend_from_slice(&CONNECTION_INFRA_STA.to_le_bytes());
    o.push(1); // conn_state
    o.push(v.wmm_idx);
    o.extend_from_slice(&[0; 6]); // bssid
    o.extend_from_slice(&wcid_idx.to_le_bytes()); // bmc_tx_wlan_idx
    o.extend_from_slice(&0u16.to_le_bytes()); // bcn_interval
    o.push(0); // dtim_period
    o.push(0); // phymode
    o.extend_from_slice(&wcid_idx.to_le_bytes()); // sta_idx
    o.extend_from_slice(&0u16.to_le_bytes()); // nonht_basic_phy
    o.push(0); // phymode_ext
    o.push(v.link_idx);
    o
}

/// `struct sta_req_hdr` + the given TLVs (`mt76_connac_mcu_alloc_sta_req` and
/// `mt76_connac_mcu_add_tlv`: `tlv_num` counts them).
pub fn sta_req(bss_idx: u8, wlan_idx: u16, muar_idx: u8, tlvs: &[Vec<u8>]) -> Vec<u8> {
    let mut o = alloc::vec![bss_idx, (wlan_idx & 0xff) as u8];
    o.extend_from_slice(&(tlvs.len() as u16).to_le_bytes());
    o.push(1); // is_tlv_append
    o.push(muar_idx);
    o.push((wlan_idx >> 8) as u8);
    o.push(0);
    for t in tlvs {
        o.extend_from_slice(t);
    }
    o
}

/// `mt76_connac_mcu_sta_basic_tlv` (20 bytes) for the peer AP of a station
/// interface (`link_sta` present, `NL80211_IFTYPE_STATION`, not p2p).
pub fn sta_rec_basic_ap(aid: u16, peer: &[u8; 6], qos: bool, conn_state: u8, newly: bool) -> Vec<u8> {
    let mut extra = EXTRA_INFO_VER;
    if newly && conn_state != CONN_STATE_DISCONNECT {
        extra |= EXTRA_INFO_NEW;
    }
    let mut o = Vec::new();
    tlv_hdr(&mut o, STA_REC_BASIC, 20);
    o.extend_from_slice(&CONNECTION_INFRA_AP.to_le_bytes());
    o.push(conn_state);
    o.push(qos as u8);
    o.extend_from_slice(&aid.to_le_bytes());
    o.extend_from_slice(peer);
    o.extend_from_slice(&extra.to_le_bytes());
    o
}

/// The interface's own (broadcast) station record: no `link_sta`. `bssid` is
/// all zero before a BSS is chosen, then the broadcast address is sent.
pub fn sta_rec_basic_bc(bssid: Option<&[u8; 6]>, aid: u16, conn_state: u8, newly: bool) -> Vec<u8> {
    let mut extra = EXTRA_INFO_VER;
    if newly && conn_state != CONN_STATE_DISCONNECT {
        extra |= EXTRA_INFO_NEW;
    }
    let mut o = Vec::new();
    tlv_hdr(&mut o, STA_REC_BASIC, 20);
    o.extend_from_slice(&CONNECTION_INFRA_BC.to_le_bytes());
    o.push(conn_state);
    o.push(0);
    match bssid {
        Some(b) => {
            o.extend_from_slice(&aid.to_le_bytes());
            o.extend_from_slice(b);
        }
        None => {
            o.extend_from_slice(&0u16.to_le_bytes());
            o.extend_from_slice(&[0xff; 6]);
        }
    }
    o.extend_from_slice(&extra.to_le_bytes());
    o
}

/// `STA_REC_STATE` tlv (`struct sta_rec_state`, 12 bytes).
pub fn sta_rec_state(state: u8, vht_opmode: u8) -> Vec<u8> {
    let mut o = Vec::new();
    tlv_hdr(&mut o, STA_REC_STATE, 12);
    o.extend_from_slice(&0u32.to_le_bytes());
    o.push(state);
    o.push(vht_opmode);
    o.push(0);
    o.push(0);
    o
}

// ---- remain on channel ----------------------------------------------------

pub const UNI_ROC_ACQUIRE: u16 = 0;
pub const UNI_ROC_ABORT: u16 = 1;
pub const UNI_EVENT_ROC_GRANT: u16 = 0;
pub const MT7921_ROC_REQ_JOIN: u8 = 0;
pub const MT7921_ROC_REQ_ROC: u8 = 1;
pub const CMD_CBW_20MHZ: u8 = 0;

/// `mt7921_mcu_set_roc` (`UNI_CMD(ROC)`, acquire) for a 20 MHz window.
/// `band` is 1 (2.4), 2 (5) or 3 (6 GHz); `center_ch` is the channel number of
/// the centre frequency.
pub fn roc_acquire(bss_idx: u8, token: u8, ch: u8, center_ch: u8, band: u8, reqtype: u8, duration_ms: u32) -> Vec<u8> {
    let sco = if ch < center_ch {
        1
    } else if ch > center_ch {
        3
    } else {
        0
    };
    let mut o = alloc::vec![0u8; 4];
    tlv_hdr(&mut o, UNI_ROC_ACQUIRE, 24);
    o.extend_from_slice(&[
        bss_idx, token, ch, sco, band, CMD_CBW_20MHZ, center_ch, 0, CMD_CBW_20MHZ, center_ch, 0, reqtype,
    ]);
    o.extend_from_slice(&duration_ms.to_le_bytes());
    o.extend_from_slice(&[0xff, 0, 0, 0]); // dbdcband auto, rsv
    o
}

/// `mt7921_mcu_abort_roc` (`UNI_CMD(ROC)`, abort).
pub fn roc_abort(bss_idx: u8, token: u8) -> Vec<u8> {
    let mut o = alloc::vec![0u8; 4];
    tlv_hdr(&mut o, UNI_ROC_ABORT, 12);
    o.extend_from_slice(&[bss_idx, token, 0xff, 0, 0, 0, 0, 0]);
    o
}

/// `struct mt7921_roc_grant_tlv`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RocGrant {
    pub bss_idx: u8,
    pub token: u8,
    pub status: u8,
    pub primary_channel: u8,
    pub reqtype: u8,
    pub max_interval_ms: u32,
}

/// `mt7921_mcu_uni_roc_event`: the grant sits 4 bytes past the RXD
/// (`rxd->tlv + 4`). `buf` is the whole event. `None` if the tag is not a grant.
pub fn parse_roc_grant(buf: &[u8]) -> Result<Option<RocGrant>, McuErr> {
    let g = buf.get(MCU_RXD_LEN + 4..).ok_or(McuErr::Short)?;
    if g.len() < 20 {
        return Err(McuErr::Short);
    }
    if u16::from_le_bytes([g[0], g[1]]) != UNI_EVENT_ROC_GRANT {
        return Ok(None);
    }
    Ok(Some(RocGrant {
        bss_idx: g[4],
        token: g[5],
        status: g[6],
        primary_channel: g[7],
        reqtype: g[13],
        max_interval_ms: u32::from_le_bytes([g[16], g[17], g[18], g[19]]),
    }))
}

/// `struct mt76_connac_beacon_loss_event` (the payload after the RXD).
pub fn parse_beacon_loss(buf: &[u8]) -> Result<(u8, u8), McuErr> {
    let p = buf.get(MCU_RXD_LEN..).ok_or(McuErr::Short)?;
    if p.len() < 2 {
        return Err(McuErr::Short);
    }
    Ok((p[0], p[1]))
}

// ---- channel domain -------------------------------------------------------

/// `mt76_connac_mcu_set_channel_domain` (`CE_CMD(SET_CHAN_DOMAIN)`): the
/// 12-byte header then `{hw_value le16, pad le16, flags le32}` per channel.
/// `chans` lists (hw_value, cfg80211 flags) of the enabled 2.4, 5 and 6 GHz
/// channels in that order, with the per-band counts.
pub fn channel_domain(alpha2: [u8; 2], chans: &[(u16, u32)], n_2g: u8, n_5g: u8, n_6g: u8) -> Vec<u8> {
    let mut o = alloc::vec![alpha2[0], alpha2[1], 0, 0];
    o.extend_from_slice(&[0, 3, 3, 0, n_2g, n_5g, n_6g, 0]); // bw_2g, bw_5g, bw_6g, pad, counts, pad2
    for &(hw, fl) in chans {
        o.extend_from_slice(&hw.to_le_bytes());
        o.extend_from_slice(&0u16.to_le_bytes());
        o.extend_from_slice(&fl.to_le_bytes());
    }
    o
}

// ---- hardware init -----------------------------------------------------------------

/// `mt7921_mcu_set_eeprom`: calibration from the efuse, whole format.
pub fn efuse_buffer_mode() -> Vec<u8> {
    alloc::vec![0, 1, 0, 0] // EE_MODE_EFUSE, EE_FORMAT_WHOLE, len 0
}

pub const EE_HW_TYPE: u32 = 0x55b;
pub const EE_HW_TYPE_ENCAP: u8 = 1 << 0;
const EE_BLOCK: u32 = 16;

/// `mt7921_mcu_read_eeprom` (`EXT_QUERY(EFUSE_ACCESS)`): the 16-byte block holding `offset`.
pub fn efuse_access(offset: u32) -> Vec<u8> {
    let mut o = alloc::vec![0u8; 8 + EE_BLOCK as usize]; // bounded: EE_BLOCK
    o[0..4].copy_from_slice(&(offset & !(EE_BLOCK - 1)).to_le_bytes());
    o
}

/// The byte at `offset` from the answer (`struct mt7921_mcu_eeprom_info`).
pub fn parse_efuse_access(p: &[u8], offset: u32) -> Option<u8> {
    p.get(8 + (offset % EE_BLOCK) as usize).copied()
}

/// `mt76_connac_mcu_set_rts_thresh` (`EXT_CMD(PROTECT_CTRL)`).
pub fn rts_thresh(len: u32, band: u8) -> Vec<u8> {
    let mut o = alloc::vec![1, band, 0, 0];
    o.extend_from_slice(&len.to_le_bytes());
    o.extend_from_slice(&2u32.to_le_bytes());
    o
}

/// `MT792x_CHIP_CAP_CLC_EVT_EN` in `NicCapab::chip_cap`: `SET_CLC` is answered.
pub const CHIP_CAP_CLC_EVT_EN: u64 = 1 << 0;
pub const ENVIRON_INDOOR: u8 = 1;

/// `__mt7921_mcu_set_clc` (`CE_CMD(SET_CLC)`), one rule. Without ACPI tables:
/// `acpi_conf` 0, `mtcl_conf` "invalid"; the 6 GHz power type is unset.
pub fn set_clc(idx: u8, env: u8, evt: bool, rule: &super::fw::ClcRule) -> Vec<u8> {
    const HDR: usize = 76;
    let mut o = alloc::vec![0u8; HDR];
    o[0] = 1; // ver
    o[2..4].copy_from_slice(&((HDR + rule.data.len()) as u16).to_le_bytes());
    o[4] = idx;
    o[5] = env;
    o[7] = evt as u8; // CLC_CAP_EVT_EN
    o[8..10].copy_from_slice(&rule.alpha2);
    o[10..12].copy_from_slice(&rule.kind);
    o[13] = 0xff; // mtcl_conf
    o.extend_from_slice(rule.data);
    o
}

/// `struct mt7921_clc_info_tlv` 4 bytes into the answer: `chan_conf`, one bit
/// per UNII-4..8 range. `None` when the answer carries no TLV.
pub fn parse_clc_info(p: &[u8]) -> Option<u8> {
    p.get(8).copied()
}

/// `mt76_connac_mcu_set_mac_enable` (`EXT_CMD(MAC_INIT_CTRL)`).
pub fn mac_enable(band: u8, enable: bool) -> Vec<u8> {
    alloc::vec![enable as u8, band, 0, 0]
}

/// `mt7921_mcu_set_chan_info` as `EXT_CMD(SET_RX_PATH)`: 20 MHz on `ch`, `chains` the antenna
/// mask, `band` the nl80211 number.
pub fn rx_path(ch: u8, band: u8, chains: u8) -> Vec<u8> {
    let mut o = alloc::vec![0u8; 76];
    o[..5].copy_from_slice(&[ch, ch, CMD_CBW_20MHZ, chains.count_ones() as u8, chains]);
    o[10] = band;
    o
}

/// `mt7921_mcu_set_rxfilter` with a whole filter word (`CE_CMD(SET_RX_FILTER)`, not answered).
pub fn rx_filter(fif: u32) -> Vec<u8> {
    let mut o = alloc::vec![0u8; 68];
    o[4] = 1;
    o[8..12].copy_from_slice(&fif.to_le_bytes());
    o
}

// ---- scan --------------------------------------------------------------------------

/// What `hw_scan` asks for.
#[derive(Clone, Debug, Default)]
pub struct ScanReq {
    /// Send probe requests (with `ssid`, or the wildcard); false listens only.
    pub active: bool,
    pub ssid: Vec<u8>,
    /// `(band, channel)`: band 1 = 2.4, 2 = 5, 3 = 6 GHz. Empty or more than 64: every channel.
    pub chans: Vec<(u8, u8)>,
    /// Elements of the probe request after the SSID; at most 600 bytes are sent.
    pub ies: Vec<u8>,
}

/// `sizeof(struct mt76_connac_hw_scan_req)`.
pub const HW_SCAN_LEN: usize = 1186;
const SCAN_IE_LEN: usize = 600;
const SCAN_FUNC_SPLIT_SCAN: u8 = 1 << 5;

/// `mt76_connac_mcu_hw_scan` (`CE_CMD(START_HW_SCAN)`) for the mt7921 (dwell
/// times 0: the firmware's own). `seq` already carries the band in bit 7.
pub fn hw_scan(seq: u8, bss_idx: u8, r: &ScanReq) -> Vec<u8> {
    let mut o = alloc::vec![0u8; HW_SCAN_LEN];
    let ssid = &r.ssid[..r.ssid.len().min(32)];
    let named = r.active && !ssid.is_empty();
    o[0] = seq;
    o[1] = bss_idx;
    o[2] = r.active as u8;
    o[3] = if named { 1 << 2 } else { 1 << 0 };
    o[4] = named as u8;
    o[5] = if r.active { 2 } else { 0 };
    o[6] = SCAN_FUNC_SPLIT_SCAN;
    o[7] = 1; // version: the fields after `ies` are valid
    if named {
        o[8..12].copy_from_slice(&(ssid.len() as u32).to_le_bytes());
        o[12..12 + ssid.len()].copy_from_slice(ssid);
        o[HW_SCAN_LEN - 1] = 1; // ssid_type_ext: this SSID only
    }
    if !r.chans.is_empty() && r.chans.len() <= 64 {
        o[158] = 4; // the listed channels
        o[159] = r.chans.len().min(32) as u8;
        o[826] = r.chans.len().saturating_sub(32) as u8;
        for (i, &(band, ch)) in r.chans.iter().enumerate() {
            let at = if i < 32 { 160 + 2 * i } else { 830 + 2 * (i - 32) };
            o[at] = band;
            o[at + 1] = ch;
        }
    }
    let ies = &r.ies[..r.ies.len().min(SCAN_IE_LEN)];
    o[224..226].copy_from_slice(&(ies.len() as u16).to_le_bytes());
    o[226..226 + ies.len()].copy_from_slice(ies);
    o[1110..1116].fill(0xff); // bssid: any
    o
}

/// `mt76_connac_mcu_cancel_hw_scan`.
pub fn cancel_hw_scan(seq: u8) -> Vec<u8> {
    alloc::vec![seq, 0, 0, 0]
}

/// The sequence number of a SCAN_DONE event (`struct mt76_connac_hw_scan_done`), else `None`.
pub fn parse_scan_done(ev: &[u8]) -> Option<u8> {
    if McuRxd::parse(ev).ok()?.eid != event::SCAN_DONE {
        return None;
    }
    ev.get(MCU_RXD_LEN).copied()
}

// ---- connection: BSS_INFO -----------------------------------------------------------

pub const UNI_BSS_INFO_RLM: u16 = 2;
pub const UNI_BSS_INFO_QBSS: u16 = 15;

/// `CMD_CBW_*` (`CMD_CBW_20MHZ` is above).
pub const CMD_CBW_40MHZ: u8 = 1;
pub const CMD_CBW_80MHZ: u8 = 2;
pub const CMD_CBW_160MHZ: u8 = 3;

/// `mt76_connac_bss_qos_tlv`, sent behind the BASIC tag in one request.
pub fn bss_qos(qos: bool) -> Vec<u8> {
    let mut o = Vec::new();
    tlv_hdr(&mut o, UNI_BSS_INFO_QBSS, 8);
    o.extend_from_slice(&[qos as u8, 0, 0, 0]);
    o
}

/// `mt76_connac_mcu_uni_set_chctx`: the whole BSS_INFO request with the RLM
/// tag. `band` is the nl80211 number (0 = 2.4, 1 = 5, 3 = 6 GHz), `chains` the
/// antenna mask.
pub fn uni_bss_rlm(bss_idx: u8, ch: u8, center_ch: u8, bw: u8, band: u8, chains: u8) -> Vec<u8> {
    let sco = match ch.cmp(&center_ch) {
        core::cmp::Ordering::Less => 1,
        core::cmp::Ordering::Greater => 3,
        core::cmp::Ordering::Equal => 0,
    };
    let ht_op = if bw == CMD_CBW_20MHZ { 0 } else { 4 }; // 40 MHz allowed
    let mut o = alloc::vec![bss_idx, 0, 0, 0];
    tlv_hdr(&mut o, UNI_BSS_INFO_RLM, 16);
    o.extend_from_slice(&[ch, center_ch, 0, bw, chains.count_ones() as u8, chains, 1, ht_op, sco, band, 0, 0]);
    o
}

/// One access category of `SET_EDCA_PARMS`, the values of mac80211's
/// `ieee80211_tx_queue_params` (windows, not exponents); a window of 0 = the
/// firmware default.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Edca {
    pub cw_min: u16,
    pub cw_max: u16,
    pub txop: u16,
    pub aifs: u16,
}

/// `mt7921_mcu_set_tx` (`CE_CMD(SET_EDCA_PARMS)`, not answered). `ac` in the
/// order VO, VI, BE, BK, stored in the slots Linux's `to_aci` gives them.
pub fn set_edca(bss_idx: u8, wmm_idx: u8, qos: bool, ac: &[Edca; 4]) -> Vec<u8> {
    const TO_ACI: [usize; 4] = [1, 0, 2, 3];
    let mut o = alloc::vec![0u8; 44];
    for (i, q) in ac.iter().enumerate() {
        let at = TO_ACI[i] * 10;
        let or = |v: u16, d: u16| if v == 0 { d } else { v };
        o[at..at + 2].copy_from_slice(&or(q.cw_min, 5).to_le_bytes());
        o[at + 2..at + 4].copy_from_slice(&or(q.cw_max, 10).to_le_bytes());
        o[at + 4..at + 6].copy_from_slice(&q.txop.to_le_bytes());
        o[at + 6..at + 8].copy_from_slice(&q.aifs.to_le_bytes());
    }
    o[40] = bss_idx;
    o[41] = qos as u8;
    o[42] = wmm_idx;
    o
}

/// `PHY_MODE_*` (`mt76_connac_get_phy_mode`).
pub const PHY_MODE_A: u8 = 1 << 0;
pub const PHY_MODE_B: u8 = 1 << 1;
pub const PHY_MODE_G: u8 = 1 << 2;
pub const PHY_MODE_GN: u8 = 1 << 3;
pub const PHY_MODE_AN: u8 = 1 << 4;
pub const PHY_MODE_AC: u8 = 1 << 5;

/// The BSS a station joins (or leaves), for `uni_bss_link`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BssLink {
    pub bssid: [u8; 6],
    pub beacon_int: u16,
    pub dtim: u8,
    /// `PHY_MODE_*` of our own radio on this band.
    pub phymode: u8,
    /// `PHY_TYPE_*` of the same.
    pub basic_phy: u8,
    pub qos: bool,
}

/// `mt76_connac_mcu_uni_add_bss`, first message, station: BASIC and QBSS. The BSS stays active
/// when the station leaves; only `conn_state` tells the two apart.
pub fn uni_bss_link(v: &VifLink, wcid_idx: u16, b: &BssLink, connected: bool) -> Vec<u8> {
    let mut o = uni_bss_basic_sta(v, wcid_idx, true);
    o[16] = !connected as u8;
    o[18..24].copy_from_slice(&b.bssid);
    o[26..28].copy_from_slice(&b.beacon_int.to_le_bytes());
    o[28] = b.dtim;
    o[29] = b.phymode;
    o[32..34].copy_from_slice(&(b.basic_phy as u16).to_le_bytes());
    o.extend_from_slice(&bss_qos(b.qos));
    o
}

pub const UNI_BSS_INFO_BCNFT: u16 = 22;

/// `mt7921_mcu_uni_bss_bcnft`: the beacon timing the firmware watches for losses.
pub fn uni_bss_bcnft(bss_idx: u8, beacon_int: u16, dtim: u8) -> Vec<u8> {
    let mut o = alloc::vec![bss_idx, 0, 0, 0];
    tlv_hdr(&mut o, UNI_BSS_INFO_BCNFT, 8);
    o.extend_from_slice(&beacon_int.to_le_bytes());
    o.extend_from_slice(&[dtim, 0]);
    o
}

/// `mt7921_mcu_set_bss_pm(enable = false)`: `CE_CMD(SET_BSS_ABORT)`, not answered.
pub fn bss_abort(bss_idx: u8) -> Vec<u8> {
    alloc::vec![bss_idx, 0, 0, 0]
}

// ---- connection: STA_REC -------------------------------------------------------------

pub const STA_REC_RA: u16 = 1;
pub const STA_REC_BA: u16 = 6;
pub const STA_REC_HT: u16 = 9;
pub const STA_REC_VHT: u16 = 10;
pub const STA_REC_WTBL: u16 = 13;
pub const STA_REC_HW_AMSDU: u16 = 15;
pub const STA_REC_KEY_V2: u16 = 17;
pub const STA_REC_PHY: u16 = 0x15;

/// `PHY_TYPE_BIT_*` (`mt76_connac_get_phy_mode_v2`).
pub const PHY_TYPE_HR_DSSS: u8 = 1 << 0;
pub const PHY_TYPE_ERP: u8 = 1 << 1;
pub const PHY_TYPE_OFDM: u8 = 1 << 3;
pub const PHY_TYPE_HT: u8 = 1 << 4;
pub const PHY_TYPE_VHT: u8 = 1 << 5;
pub const PHY_TYPE_HE: u8 = 1 << 6;

pub fn sta_rec_ht(ht_cap: u16) -> Vec<u8> {
    let mut o = Vec::new();
    tlv_hdr(&mut o, STA_REC_HT, 8);
    o.extend_from_slice(&ht_cap.to_le_bytes());
    o.extend_from_slice(&[0; 2]);
    o
}

/// `struct sta_rec_vht`; the mt7921 takes the long form with `rts_bw_sig`.
pub fn sta_rec_vht(cap: u32, rx_mcs_map: u16, tx_mcs_map: u16) -> Vec<u8> {
    let mut o = Vec::new();
    tlv_hdr(&mut o, STA_REC_VHT, 16);
    o.extend_from_slice(&cap.to_le_bytes());
    o.extend_from_slice(&rx_mcs_map.to_le_bytes());
    o.extend_from_slice(&tx_mcs_map.to_le_bytes());
    o.extend_from_slice(&[0; 4]);
    o
}

/// `mt76_connac_mcu_sta_amsdu_tlv`: hardware A-MSDU, 8 subframes.
/// `big_mpdu`: the peer takes 7991-byte MPDUs or longer.
pub fn sta_rec_hw_amsdu(big_mpdu: bool) -> Vec<u8> {
    let mut o = Vec::new();
    tlv_hdr(&mut o, STA_REC_HW_AMSDU, 8);
    o.extend_from_slice(&[8, big_mpdu as u8, 1, 0]);
    o
}

/// `struct sta_rec_phy`. `ampdu_factor` 0-3 and `ampdu_density` 0-7 from the
/// peer's HT capabilities.
pub fn sta_rec_phy(basic_rates: u16, phy_type: u8, ampdu_factor: u8, ampdu_density: u8, rcpi: u8) -> Vec<u8> {
    let mut o = Vec::new();
    tlv_hdr(&mut o, STA_REC_PHY, 12);
    o.extend_from_slice(&basic_rates.to_le_bytes());
    o.extend_from_slice(&[phy_type, (ampdu_factor & 3) | (ampdu_density & 7) << 2, 0, rcpi, 0, 0]);
    o
}

/// `struct sta_rec_ra_info`. `rates`: the supported legacy rates in mac80211's
/// order for the band (2.4 GHz: four CCK rates, then OFDM; else OFDM only).
pub fn sta_rec_ra(two_ghz: bool, rates: u16, ht_rx_mask: &[u8; 10]) -> Vec<u8> {
    let legacy = if two_ghz { (rates >> 4 & 0xff) << 6 | (rates & 0xf) } else { (rates & 0xff) << 6 };
    let mut o = Vec::new();
    tlv_hdr(&mut o, STA_REC_RA, 16);
    o.extend_from_slice(&legacy.to_le_bytes());
    o.extend_from_slice(ht_rx_mask);
    o
}

/// A receive block-ack session, the second message of `mt76_connac_mcu_sta_ba`.
pub fn sta_rec_ba_rx(tid: u8, enable: bool, ssn: u16, winsize: u16, amsdu: bool) -> Vec<u8> {
    let mut o = Vec::new();
    tlv_hdr(&mut o, STA_REC_BA, 12);
    o.extend_from_slice(&[tid, BA_TYPE_RECIPIENT, amsdu as u8, (enable as u8) << (tid & 7)]);
    o.extend_from_slice(&ssn.to_le_bytes());
    o.extend_from_slice(&winsize.to_le_bytes());
    o
}
const BA_TYPE_ORIGINATOR: u8 = 1;
const BA_TYPE_RECIPIENT: u8 = 2;

/// A transmit block-ack session, the second message of `mt76_connac_mcu_sta_ba`.
pub fn sta_rec_ba_tx(tid: u8, enable: bool, ssn: u16, winsize: u16) -> Vec<u8> {
    let mut o = sta_rec_ba_rx(tid, enable, ssn, winsize, false);
    o[5] = BA_TYPE_ORIGINATOR;
    o
}

pub const CIPHER_TKIP: u8 = 4;
pub const CIPHER_AES_CCMP: u8 = 5;
pub const CIPHER_GCMP: u8 = 7;
pub const CIPHER_GCMP_256: u8 = 8;
pub const CIPHER_BIP_CMAC_128: u8 = 10;

fn sec_key(o: &mut Vec<u8>, cipher: u8, key_id: u8, key: &[u8]) {
    let key = &key[..key.len().min(32)];
    o.extend_from_slice(&[cipher, 36, key_id, key.len() as u8]);
    o.extend_from_slice(key);
    o.resize(o.len() + 32 - key.len(), 0);
}

/// `mt76_connac_mcu_sta_key_tlv`, SET_KEY of one pairwise or group key (not WEP or BIP).
/// TKIP takes the 32 bytes in the order of the GTK KDE: Linux swaps the two Michael keys twice on the way.
pub fn sta_rec_key(cipher: u8, key_id: u8, key: &[u8]) -> Vec<u8> {
    let mut o = Vec::new();
    tlv_hdr(&mut o, STA_REC_KEY_V2, 44);
    o.extend_from_slice(&[0, 1, 0, 0]); // add = SET_KEY (0), n_cipher
    sec_key(&mut o, cipher, key_id, key);
    o
}

/// The same for a management group key: the firmware wants it together with
/// the CCMP group key installed before it.
pub fn sta_rec_key_bip(gtk_id: u8, gtk: &[u8; 16], igtk: &[u8; 16]) -> Vec<u8> {
    let mut o = Vec::new();
    tlv_hdr(&mut o, STA_REC_KEY_V2, 80);
    o.extend_from_slice(&[0, 2, 0, 0]);
    sec_key(&mut o, CIPHER_AES_CCMP, gtk_id, gtk);
    sec_key(&mut o, CIPHER_BIP_CMAC_128, 0, igtk);
    o
}

// ---- connection: the WTBL block nested in STA_REC -------------------------------------

/// `WTBL_RESET_AND_SET` / `WTBL_SET`.
pub const WTBL_RESET_AND_SET: u8 = 1;
pub const WTBL_SET: u8 = 2;

const WTBL_GENERIC: u16 = 0;
const WTBL_RX: u16 = 1;
const WTBL_HT: u16 = 2;
const WTBL_VHT: u16 = 3;
const WTBL_HDR_TRANS: u16 = 6;
const WTBL_BA: u16 = 8;
const WTBL_SMPS: u16 = 13;

/// `STA_REC_WTBL` around a `struct wtbl_req_hdr` and its nested TLVs; the
/// outer length covers all of them.
pub fn sta_rec_wtbl(wlan_idx: u16, op: u8, nested: &[Vec<u8>]) -> Vec<u8> {
    let n: usize = nested.iter().map(|t| t.len()).sum();
    let mut o = Vec::new();
    tlv_hdr(&mut o, STA_REC_WTBL, 12 + n);
    o.extend_from_slice(&[wlan_idx as u8, op]);
    o.extend_from_slice(&(nested.len() as u16).to_le_bytes());
    o.extend_from_slice(&[(wlan_idx >> 8) as u8, 0, 0, 0]);
    for t in nested {
        o.extend_from_slice(t);
    }
    o
}

/// `mt76_connac_mcu_wtbl_generic_tlv` for the peer AP: the GENERIC and RX entries.
pub fn wtbl_generic(peer: &[u8; 6], muar_idx: u8, qos: bool, aid: u16) -> [Vec<u8>; 2] {
    let mut g = Vec::new();
    tlv_hdr(&mut g, WTBL_GENERIC, 20);
    g.extend_from_slice(peer);
    g.extend_from_slice(&[muar_idx, 0, 0, qos as u8, 0, 0]);
    g.extend_from_slice(&aid.to_le_bytes());
    g.extend_from_slice(&[0, 0]);
    let mut r = Vec::new();
    tlv_hdr(&mut r, WTBL_RX, 12);
    r.extend_from_slice(&[0, 1, 1, 1, 0, 0, 0, 0]); // rca1, rca2, rv
    [g, r]
}

/// `mt76_connac_mcu_wtbl_hdr_trans_tlv`, station: to-DS, receive translation off.
pub fn wtbl_hdr_trans() -> Vec<u8> {
    let mut o = Vec::new();
    tlv_hdr(&mut o, WTBL_HDR_TRANS, 8);
    o.extend_from_slice(&[1, 0, 1, 0]);
    o
}

/// `mt76_connac_mcu_wtbl_ht_tlv` without 6 GHz and SMPS: the HT entry, the VHT
/// one when the peer has it (`vht_cap`), SMPS off. LDPC follows the peer; the
/// A-MPDU factor is the larger of the two.
pub fn wtbl_ht(ht_cap: u16, ampdu_factor: u8, ampdu_density: u8, vht_cap: Option<u32>) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    let af = ampdu_factor.max(vht_cap.map_or(0, |c| (c >> 23 & 7) as u8));
    let mut o = Vec::new();
    tlv_hdr(&mut o, WTBL_HT, 12);
    o.extend_from_slice(&[1, (ht_cap & 1) as u8, af, ampdu_density, 0, 0, 0, 0]);
    out.push(o);
    if let Some(c) = vht_cap {
        let mut o = Vec::new();
        tlv_hdr(&mut o, WTBL_VHT, 12);
        o.extend_from_slice(&[(c >> 4 & 1) as u8, 0, 1, 0, 0, 0, 0, 0]);
        out.push(o);
    }
    out.push(wtbl_smps());
    out
}

/// SM power save off, the one entry of `mt76_connac_mcu_wtbl_ht_tlv` a peer without HT gets.
pub fn wtbl_smps() -> Vec<u8> {
    let mut o = Vec::new();
    tlv_hdr(&mut o, WTBL_SMPS, 8);
    o.extend_from_slice(&[0; 4]);
    o
}

/// `mt76_connac_mcu_wtbl_ba_tlv`, receive side: the first message of a receive block-ack session.
pub fn wtbl_ba_rx(peer: &[u8; 6], tid: u8, enable: bool, winsize: u16) -> Vec<u8> {
    let mut o = Vec::new();
    tlv_hdr(&mut o, WTBL_BA, 28);
    o.extend_from_slice(&[tid, BA_TYPE_RECIPIENT, 0, 0, 0, 0, 0, 0]);
    o.extend_from_slice(&(if enable { winsize } else { 0 }).to_le_bytes());
    o.extend_from_slice(peer);
    o.extend_from_slice(&[tid, 0, 1, 0, 0, 0, 0, 0]); // rst_ba_tid, RST_BA_MAC_TID_MATCH, rst_ba_sb
    o
}

/// The same, transmit side.
pub fn wtbl_ba_tx(tid: u8, enable: bool, ssn: u16, winsize: u16) -> Vec<u8> {
    let mut o = Vec::new();
    tlv_hdr(&mut o, WTBL_BA, 28);
    o.extend_from_slice(&[tid, BA_TYPE_ORIGINATOR, 0, 0]);
    o.extend_from_slice(&(if enable { ssn } else { 0 }).to_le_bytes());
    o.extend_from_slice(&[enable as u8, 0]);
    o.extend_from_slice(&(if enable { winsize } else { 0 }).to_le_bytes());
    o.extend_from_slice(&[0; 14]);
    o
}
