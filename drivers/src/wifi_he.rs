// SPDX-License-Identifier: BSD-3-Clause-Clear
//! 802.11ax (HE) elements of a station and their mapping to the MT7921
//! firmware: HE Capabilities, HE Operation and HE 6 GHz Band Capabilities
//! elements (build and parse), our capabilities as Linux's mt7921 advertises
//! them, and the `STA_REC` HE / `BSS_INFO` HE TLVs the firmware wants.
//! Pure computation over byte slices (host tested in drivers/mt7921-tests);
//! parsers bounds-check and return None on malformed input.
//!
//! Translated from Linux's drivers/net/wireless/mediatek/mt76/
//! mt7921/main.c (`mt7921_init_he_caps`), mt76_connac_mac.c
//! (`mt76_connac_gen_ppe_thresh`), mt76_connac_mcu.{h,c}
//! (`mt76_connac_mcu_sta_he_tlv`, `_sta_he_tlv_v2`, `_uni_bss_he_tlv`,
//! `struct sta_rec_he`, `sta_rec_he_v2`, `sta_rec_he_6g_capa`,
//! `bss_info_uni_he`, `bss_info_uni_bss_color`).
//! The bit values of the HE fields are 802.11ax (IEEE 802.11-2020 9.4.2.248,
//! 9.4.2.249, 9.4.2.257) numbers; mac80211 was consulted as a reference for
//! them only, no mac80211 code is used.
//!
//! Copyright (C) MediaTek Inc., Lorenzo Bianconi. Licensed under the Clear BSD
//! License (BSD-3-Clause-Clear): the full notice, conditions and disclaimer
//! are in drivers/src/mt76/LICENSE.mt76 and apply to this file.

use alloc::vec::Vec;

/// Element ID "Element ID Extension" and the HE extension IDs.
pub const EID_EXTENSION: u8 = 255;
pub const EXT_HE_CAPS: u8 = 35;
pub const EXT_HE_OPER: u8 = 36;
pub const EXT_HE_6GHZ_CAPA: u8 = 59;

// ---- HE MAC capability bits (mac_cap_info[n]) ------------------------------
pub const MAC0_HTC_HE: u8 = 0x01;
pub const MAC1_TF_MAC_PAD_DUR_16US: u8 = 0x08;
pub const MAC1_TF_MAC_PAD_DUR_MASK: u8 = 0x0c;
pub const MAC2_BSR: u8 = 0x08;
pub const MAC3_OMI_CONTROL: u8 = 0x02;
pub const MAC3_MAX_AMPDU_LEN_EXP_EXT_3: u8 = 0x18;
pub const MAC3_MAX_AMPDU_LEN_EXP_MASK: u8 = 0x18;
pub const MAC4_BQR: u8 = 0x04;
pub const MAC4_AMSDU_IN_AMPDU: u8 = 0x40;
pub const MAC5_OM_CTRL_UL_MU_DATA_DIS_RX: u8 = 0x10;

// ---- HE PHY capability bits (phy_cap_info[n]) ------------------------------
pub const PHY0_40MHZ_IN_2G: u8 = 0x02;
pub const PHY0_40_80MHZ_IN_5G: u8 = 0x04;
pub const PHY0_160MHZ_IN_5G: u8 = 0x08;
pub const PHY0_80P80MHZ_IN_5G: u8 = 0x10;
pub const PHY0_RU_MAPPING_IN_2G: u8 = 0x20;
pub const PHY0_RU_MAPPING_IN_5G: u8 = 0x40;
pub const PHY0_CHANNEL_WIDTH_SET_MASK: u8 = 0xfe;
pub const PHY1_PREAMBLE_PUNC_RX_MASK: u8 = 0x0f;
pub const PHY1_DEVICE_CLASS_A: u8 = 0x10;
pub const PHY1_LDPC_CODING_IN_PAYLOAD: u8 = 0x20;
pub const PHY1_HE_LTF_AND_GI_0_8US: u8 = 0x40;
pub const PHY2_NDP_4X_LTF_AND_3_2US: u8 = 0x02;
pub const PHY2_STBC_TX_UNDER_80MHZ: u8 = 0x04;
pub const PHY2_STBC_RX_UNDER_80MHZ: u8 = 0x08;
pub const PHY2_UL_MU_FULL_MU_MIMO: u8 = 0x40;
pub const PHY2_UL_MU_PARTIAL_MU_MIMO: u8 = 0x80;
pub const PHY3_DCM_MAX_CONST_TX_QPSK: u8 = 0x02;
pub const PHY3_DCM_MAX_CONST_TX_MASK: u8 = 0x03;
pub const PHY3_DCM_MAX_TX_NSS_2: u8 = 0x04;
pub const PHY3_DCM_MAX_CONST_RX_QPSK: u8 = 0x10;
pub const PHY3_DCM_MAX_CONST_RX_MASK: u8 = 0x18;
pub const PHY3_DCM_MAX_RX_NSS_2: u8 = 0x20;
pub const PHY4_SU_BEAMFORMEE: u8 = 0x01;
pub const PHY4_BEAMFORMEE_MAX_STS_UNDER_80MHZ_4: u8 = 0x0c;
pub const PHY4_BEAMFORMEE_MAX_STS_ABOVE_80MHZ_4: u8 = 0x60;
pub const PHY5_NG16_SU_FEEDBACK: u8 = 0x40;
pub const PHY5_NG16_MU_FEEDBACK: u8 = 0x80;
pub const PHY6_CODEBOOK_SIZE_42_SU: u8 = 0x01;
pub const PHY6_CODEBOOK_SIZE_75_MU: u8 = 0x02;
pub const PHY6_TRIG_CQI_FB: u8 = 0x10;
pub const PHY6_PARTIAL_BW_EXT_RANGE: u8 = 0x20;
pub const PHY6_PPE_THRESHOLD_PRESENT: u8 = 0x80;
pub const PHY7_POWER_BOOST_FACTOR_SUPP: u8 = 0x02;
pub const PHY7_SU_MU_PPDU_4XLTF_AND_0_8US_GI: u8 = 0x04;
pub const PHY7_STBC_TX_ABOVE_80MHZ: u8 = 0x40;
pub const PHY7_STBC_RX_ABOVE_80MHZ: u8 = 0x80;
pub const PHY8_ER_SU_PPDU_4XLTF_AND_0_8US_GI: u8 = 0x01;
pub const PHY8_20MHZ_IN_40MHZ_HE_PPDU_IN_2G: u8 = 0x02;
pub const PHY8_20MHZ_IN_160MHZ_HE_PPDU: u8 = 0x04;
pub const PHY8_80MHZ_IN_160MHZ_HE_PPDU: u8 = 0x08;
pub const PHY8_ER_SU_1XLTF_AND_0_8US_GI: u8 = 0x10;
pub const PHY8_DCM_MAX_RU_484: u8 = 0x40;
pub const PHY8_DCM_MAX_RU_MASK: u8 = 0xc0;
pub const PHY9_LONGER_THAN_16_SIGB_OFDM_SYM: u8 = 0x01;
pub const PHY9_NON_TRIGGERED_CQI_FEEDBACK: u8 = 0x02;
pub const PHY9_TX_1024_QAM_LESS_THAN_242_TONE_RU: u8 = 0x04;
pub const PHY9_RX_1024_QAM_LESS_THAN_242_TONE_RU: u8 = 0x08;
pub const PHY9_RX_FULL_BW_SU_USING_MU_WITH_COMP_SIGB: u8 = 0x10;
pub const PHY9_RX_FULL_BW_SU_USING_MU_WITH_NON_COMP_SIGB: u8 = 0x20;
pub const PHY9_NOMINAL_PKT_PADDING_16US: u8 = 0x2;
pub const PHY9_NOMINAL_PKT_PADDING_SHIFT: u8 = 6;

/// HE MCS map codes (2 bits per spatial stream, stream 1 in the low bits).
pub const MCS_SUPPORT_0_7: u16 = 0;
pub const MCS_SUPPORT_0_9: u16 = 1;
pub const MCS_SUPPORT_0_11: u16 = 2;
pub const MCS_NOT_SUPPORTED: u16 = 3;

/// PPE thresholds header: NSS (bits 0-2), RU index bitmask (bits 3-6); each
/// (NSS, RU) pair carries two 3-bit PPET values.
pub const PPE_THRES_NSS_MASK: u8 = 0x07;
pub const PPE_THRES_RU_INDEX_BITMASK_MASK: u8 = 0x78;
pub const PPE_THRES_RU_INDEX_BITMASK_POS: u8 = 3;
pub const PPE_THRES_INFO_PPET_SIZE: usize = 3;

// ---- HE Operation parameter bits (24 bit params + 8 bit BSS color info) ----
pub const OPER_DFLT_PE_DURATION_MASK: u32 = 0x0000_0007;
pub const OPER_TWT_REQUIRED: u32 = 0x0000_0008;
pub const OPER_RTS_THRESHOLD_MASK: u32 = 0x0000_3ff0;
pub const OPER_RTS_THRESHOLD_OFFSET: u32 = 4;
pub const OPER_VHT_OPER_INFO: u32 = 0x0000_4000;
pub const OPER_CO_HOSTED_BSS: u32 = 0x0000_8000;
pub const OPER_ER_SU_DISABLE: u32 = 0x0001_0000;
pub const OPER_6GHZ_OP_INFO: u32 = 0x0002_0000;
pub const OPER_BSS_COLOR_MASK: u32 = 0x3f00_0000;
pub const OPER_BSS_COLOR_OFFSET: u32 = 24;
pub const OPER_PARTIAL_BSS_COLOR: u32 = 0x4000_0000;
pub const OPER_BSS_COLOR_DISABLED: u32 = 0x8000_0000;

/// HE 6 GHz Band Capabilities field (16 bits).
pub const CAP6_MIN_MPDU_START: u16 = 0x0007;
pub const CAP6_MAX_AMPDU_LEN_EXP: u16 = 0x0038;
pub const CAP6_MAX_MPDU_LEN: u16 = 0x00c0;
pub const CAP6_SM_PS: u16 = 0x0600;
pub const CAP6_RD_RESPONDER: u16 = 0x0800;
pub const CAP6_RX_ANTPAT_CONS: u16 = 0x1000;
pub const CAP6_TX_ANTPAT_CONS: u16 = 0x2000;

/// VHT capability fields `mt7921_init_he_caps` reads for the 6 GHz band.
pub const VHT_CAP_MAX_MPDU_MASK: u32 = 0x0000_0003;
pub const VHT_CAP_MAX_A_MPDU_EXP_MASK: u32 = 0x0380_0000;
pub const VHT_CAP_MAX_A_MPDU_EXP_SHIFT: u32 = 23;
pub const VHT_CAP_RX_ANTENNA_PATTERN: u32 = 0x1000_0000;
pub const VHT_CAP_TX_ANTENNA_PATTERN: u32 = 0x2000_0000;

// ---- our capabilities --------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Band {
    B2g,
    B5g,
    B6g,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Chip {
    Mt7921,
    /// `is_mt7922()`: 160 MHz in 5/6 GHz.
    Mt7922,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum IfType {
    Station,
    Ap,
}

/// `struct ieee80211_sta_he_cap` (without `has_he`): the fixed part of the HE
/// Capabilities element, the MCS/NSS sets and the PPE thresholds.
#[derive(Clone, PartialEq, Eq, Debug, Default)]
pub struct HeCap {
    pub mac: [u8; 6],
    pub phy: [u8; 11],
    pub rx_mcs_80: u16,
    pub tx_mcs_80: u16,
    pub rx_mcs_160: u16,
    pub tx_mcs_160: u16,
    pub rx_mcs_80p80: u16,
    pub tx_mcs_80p80: u16,
    /// PPE thresholds field as carried (empty without the "present" bit).
    pub ppe: Vec<u8>,
}

/// `mt76_connac_gen_ppe_thresh`: the PPE thresholds field for `nss` streams
/// (nominal 16 us / 8 us for all RUs) as Linux fills it, trimmed to
/// `ieee80211_he_ppe_size` bytes.
pub fn gen_ppe_thresh(nss: u8, band: Band) -> Vec<u8> {
    const PAT: [u8; 3] = [0x1c, 0xc7, 0x71]; // ppet16_ppet8_ru3_ru0
    let ru_bit_mask: u8 = if band == Band::B2g { 0x3 } else { 0xf };
    let hdr = ((nss - 1) & PPE_THRES_NSS_MASK)
        | ((ru_bit_mask << PPE_THRES_RU_INDEX_BITMASK_POS) & PPE_THRES_RU_INDEX_BITMASK_MASK);
    let ppet_bits = PPE_THRES_INFO_PPET_SIZE * nss as usize * ru_bit_mask.count_ones() as usize * 2;
    let ppet_size = ppet_bits.div_ceil(8);
    let mut v = alloc::vec![0u8; 1 + ppet_size];
    v[0] = hdr;
    let mut i = 0;
    while i < ppet_size - 1 {
        v[i + 1] = PAT[i % 3];
        i += 1;
    }
    v[i + 1] = PAT[i % 3] & (0xffu8 >> (8 - (ppet_bits - 1) % 8));
    v
}

/// `mt7921_init_he_caps` for one band and interface type; `nss` is
/// `hweight8(chainmask)`.
pub fn our_he_cap(chip: Chip, band: Band, nss: u8, iftype: IfType) -> HeCap {
    let mut mcs_map = 0u16;
    for i in 0..8u16 {
        let code = if i < nss as u16 { MCS_SUPPORT_0_11 } else { MCS_NOT_SUPPORTED };
        mcs_map |= code << (i * 2);
    }
    let mut c = HeCap::default();
    let is7922 = chip == Chip::Mt7922;

    c.mac[0] = MAC0_HTC_HE;
    c.mac[3] = MAC3_OMI_CONTROL | MAC3_MAX_AMPDU_LEN_EXP_EXT_3;
    c.mac[4] = MAC4_AMSDU_IN_AMPDU;
    c.phy[0] = if band == Band::B2g { PHY0_40MHZ_IN_2G } else { PHY0_40_80MHZ_IN_5G };
    c.phy[1] = PHY1_LDPC_CODING_IN_PAYLOAD;
    c.phy[2] = PHY2_NDP_4X_LTF_AND_3_2US
        | PHY2_STBC_TX_UNDER_80MHZ
        | PHY2_STBC_RX_UNDER_80MHZ
        | PHY2_UL_MU_FULL_MU_MIMO
        | PHY2_UL_MU_PARTIAL_MU_MIMO;

    match iftype {
        IfType::Ap => {
            c.mac[2] |= MAC2_BSR;
            c.mac[4] |= MAC4_BQR;
            c.mac[5] |= MAC5_OM_CTRL_UL_MU_DATA_DIS_RX;
            c.phy[3] |= PHY3_DCM_MAX_CONST_TX_QPSK | PHY3_DCM_MAX_CONST_RX_QPSK;
            c.phy[6] |= PHY6_PARTIAL_BW_EXT_RANGE | PHY6_PPE_THRESHOLD_PRESENT;
            c.phy[9] |= PHY9_TX_1024_QAM_LESS_THAN_242_TONE_RU | PHY9_RX_1024_QAM_LESS_THAN_242_TONE_RU;
            if is7922 {
                c.phy[0] |= PHY0_160MHZ_IN_5G;
            }
        }
        IfType::Station => {
            c.mac[1] |= MAC1_TF_MAC_PAD_DUR_16US;
            c.phy[0] |= if band == Band::B2g { PHY0_RU_MAPPING_IN_2G } else { PHY0_RU_MAPPING_IN_5G };
            c.phy[1] |= PHY1_DEVICE_CLASS_A | PHY1_HE_LTF_AND_GI_0_8US;
            c.phy[3] |= PHY3_DCM_MAX_CONST_TX_QPSK | PHY3_DCM_MAX_CONST_RX_QPSK;
            c.phy[4] |= PHY4_SU_BEAMFORMEE | PHY4_BEAMFORMEE_MAX_STS_UNDER_80MHZ_4;
            c.phy[5] |= PHY5_NG16_SU_FEEDBACK | PHY5_NG16_MU_FEEDBACK;
            c.phy[6] |= PHY6_CODEBOOK_SIZE_42_SU
                | PHY6_CODEBOOK_SIZE_75_MU
                | PHY6_TRIG_CQI_FB
                | PHY6_PARTIAL_BW_EXT_RANGE
                | PHY6_PPE_THRESHOLD_PRESENT;
            c.phy[7] |= PHY7_POWER_BOOST_FACTOR_SUPP | PHY7_SU_MU_PPDU_4XLTF_AND_0_8US_GI;
            c.phy[8] |= PHY8_20MHZ_IN_40MHZ_HE_PPDU_IN_2G | PHY8_DCM_MAX_RU_484;
            c.phy[9] |= PHY9_LONGER_THAN_16_SIGB_OFDM_SYM
                | PHY9_NON_TRIGGERED_CQI_FEEDBACK
                | PHY9_TX_1024_QAM_LESS_THAN_242_TONE_RU
                | PHY9_RX_1024_QAM_LESS_THAN_242_TONE_RU
                | PHY9_RX_FULL_BW_SU_USING_MU_WITH_COMP_SIGB
                | PHY9_RX_FULL_BW_SU_USING_MU_WITH_NON_COMP_SIGB;
            if is7922 {
                c.phy[0] |= PHY0_160MHZ_IN_5G;
                c.phy[4] |= PHY4_BEAMFORMEE_MAX_STS_ABOVE_80MHZ_4;
                c.phy[8] |= PHY8_20MHZ_IN_160MHZ_HE_PPDU | PHY8_80MHZ_IN_160MHZ_HE_PPDU;
            }
        }
    }

    c.rx_mcs_80 = mcs_map;
    c.tx_mcs_80 = mcs_map;
    if is7922 {
        c.rx_mcs_160 = mcs_map;
        c.tx_mcs_160 = mcs_map;
    }

    if c.phy[6] & PHY6_PPE_THRESHOLD_PRESENT != 0 {
        c.ppe = gen_ppe_thresh(nss, band);
    } else {
        c.phy[9] |= PHY9_NOMINAL_PKT_PADDING_16US << PHY9_NOMINAL_PKT_PADDING_SHIFT;
    }
    c
}

/// The 6 GHz Band Capabilities field `mt7921_init_he_caps` derives from the
/// 5 GHz HT A-MPDU density and VHT capability word.
pub fn he_6ghz_capa(ht_ampdu_density: u8, vht_cap: u32) -> u16 {
    let mut cap = (ht_ampdu_density as u16) & CAP6_MIN_MPDU_START;
    let exp = ((vht_cap & VHT_CAP_MAX_A_MPDU_EXP_MASK) >> VHT_CAP_MAX_A_MPDU_EXP_SHIFT) as u16;
    cap |= (exp << 3) & CAP6_MAX_AMPDU_LEN_EXP;
    let mpdu = (vht_cap & VHT_CAP_MAX_MPDU_MASK) as u16;
    cap |= (mpdu << 6) & CAP6_MAX_MPDU_LEN;
    if vht_cap & VHT_CAP_TX_ANTENNA_PATTERN != 0 {
        cap |= CAP6_TX_ANTPAT_CONS;
    }
    if vht_cap & VHT_CAP_RX_ANTENNA_PATTERN != 0 {
        cap |= CAP6_RX_ANTPAT_CONS;
    }
    cap
}

// ---- element build / parse ---------------------------------------------------

/// `ieee80211_he_mcs_nss_size`: 4 bytes, +4 with 160 MHz, +4 with 80+80.
fn mcs_nss_len(phy0: u8) -> usize {
    let mut n = 4;
    if phy0 & PHY0_160MHZ_IN_5G != 0 {
        n += 4;
    }
    if phy0 & PHY0_80P80MHZ_IN_5G != 0 {
        n += 4;
    }
    n
}

/// `ieee80211_he_ppe_size` of a PPE field starting with `hdr`.
fn ppe_len(hdr: u8, phy6: u8) -> usize {
    if phy6 & PHY6_PPE_THRESHOLD_PRESENT == 0 {
        return 0;
    }
    let ru = (hdr & PPE_THRES_RU_INDEX_BITMASK_MASK).count_ones() as usize;
    let n = ru * (1 + (hdr & PPE_THRES_NSS_MASK) as usize);
    (n * PPE_THRES_INFO_PPET_SIZE * 2 + 7).div_ceil(8)
}

/// The element body after the extension ID: MAC caps, PHY caps, MCS/NSS
/// sets, PPE thresholds.
pub fn he_cap_body(c: &HeCap) -> Vec<u8> {
    let mut v = Vec::new();
    v.extend_from_slice(&c.mac);
    v.extend_from_slice(&c.phy);
    v.extend_from_slice(&c.rx_mcs_80.to_le_bytes());
    v.extend_from_slice(&c.tx_mcs_80.to_le_bytes());
    if c.phy[0] & PHY0_160MHZ_IN_5G != 0 {
        v.extend_from_slice(&c.rx_mcs_160.to_le_bytes());
        v.extend_from_slice(&c.tx_mcs_160.to_le_bytes());
    }
    if c.phy[0] & PHY0_80P80MHZ_IN_5G != 0 {
        v.extend_from_slice(&c.rx_mcs_80p80.to_le_bytes());
        v.extend_from_slice(&c.tx_mcs_80p80.to_le_bytes());
    }
    if c.phy[6] & PHY6_PPE_THRESHOLD_PRESENT != 0 {
        v.extend_from_slice(&c.ppe);
    }
    v
}

fn ext_element(ext: u8, body: &[u8]) -> Vec<u8> {
    let mut v = alloc::vec![EID_EXTENSION, (body.len() + 1) as u8, ext];
    v.extend_from_slice(body);
    v
}

/// The complete HE Capabilities element (`ff len 23 ...`).
pub fn he_cap_element(c: &HeCap) -> Vec<u8> {
    ext_element(EXT_HE_CAPS, &he_cap_body(c))
}

/// The complete HE 6 GHz Band Capabilities element.
pub fn he_6ghz_capa_element(capa: u16) -> Vec<u8> {
    ext_element(EXT_HE_6GHZ_CAPA, &capa.to_le_bytes())
}

/// Parse an HE Capabilities element body (after the extension ID).
pub fn parse_he_cap(b: &[u8]) -> Option<HeCap> {
    if b.len() < 17 {
        return None;
    }
    let mut c = HeCap::default();
    c.mac.copy_from_slice(&b[0..6]);
    c.phy.copy_from_slice(&b[6..17]);
    let mut o = 17;
    let n = mcs_nss_len(c.phy[0]);
    if b.len() < o + n {
        return None;
    }
    let rd = |i: usize| u16::from_le_bytes([b[i], b[i + 1]]);
    c.rx_mcs_80 = rd(o);
    c.tx_mcs_80 = rd(o + 2);
    o += 4;
    if c.phy[0] & PHY0_160MHZ_IN_5G != 0 {
        c.rx_mcs_160 = rd(o);
        c.tx_mcs_160 = rd(o + 2);
        o += 4;
    }
    if c.phy[0] & PHY0_80P80MHZ_IN_5G != 0 {
        c.rx_mcs_80p80 = rd(o);
        c.tx_mcs_80p80 = rd(o + 2);
        o += 4;
    }
    if c.phy[6] & PHY6_PPE_THRESHOLD_PRESENT != 0 {
        let hdr = *b.get(o)?;
        let n = ppe_len(hdr, c.phy[6]);
        c.ppe = b.get(o..o + n)?.to_vec();
    }
    Some(c)
}

/// First extension element `ext` in a run of information elements; returns
/// the bytes after the extension ID.
pub fn find_ext(ies: &[u8], ext: u8) -> Option<&[u8]> {
    let mut i = 0;
    while i + 2 <= ies.len() {
        let id = ies[i];
        let len = ies[i + 1] as usize;
        let body = ies.get(i + 2..i + 2 + len)?;
        if id == EID_EXTENSION && len >= 1 && body[0] == ext {
            return Some(&body[1..]);
        }
        i += 2 + len;
    }
    None
}

/// The AP's HE Capabilities from a Beacon/Probe/Assoc Response IE run.
pub fn find_he_cap(ies: &[u8]) -> Option<HeCap> {
    parse_he_cap(find_ext(ies, EXT_HE_CAPS)?)
}

/// 6 GHz operation information of the HE Operation element.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct He6Oper {
    pub primary: u8,
    pub control: u8,
    pub ccfs0: u8,
    pub ccfs1: u8,
    pub min_rate: u8,
}

/// HE Operation element (body after the extension ID).
#[derive(Clone, PartialEq, Eq, Debug, Default)]
pub struct HeOper {
    /// Operation parameters (bits 0-23) and BSS color info (bits 24-31).
    pub params: u32,
    /// Basic HE-MCS and NSS set.
    pub mcs_nss: u16,
    pub vht_oper: Option<[u8; 3]>,
    pub max_coloc_bssid: Option<u8>,
    pub oper6: Option<He6Oper>,
}

impl HeOper {
    /// `bss_conf.htc_trig_based_pkt_ext`: the default PE duration.
    pub fn pe_duration(&self) -> u8 {
        (self.params & OPER_DFLT_PE_DURATION_MASK) as u8
    }
    /// `bss_conf.frame_time_rts_th`.
    pub fn rts_threshold(&self) -> u16 {
        ((self.params & OPER_RTS_THRESHOLD_MASK) >> OPER_RTS_THRESHOLD_OFFSET) as u16
    }
    /// The BSS color when the AP uses one (`he_bss_color.enabled`/`.color`).
    pub fn bss_color(&self) -> Option<u8> {
        if self.params & OPER_BSS_COLOR_DISABLED != 0 {
            return None;
        }
        Some(((self.params & OPER_BSS_COLOR_MASK) >> OPER_BSS_COLOR_OFFSET) as u8)
    }
}

/// Parse an HE Operation element body (after the extension ID); the
/// optional parts are present as the parameter bits say.
pub fn parse_he_oper(b: &[u8]) -> Option<HeOper> {
    if b.len() < 6 {
        return None;
    }
    let params = u32::from_le_bytes([b[0], b[1], b[2], b[3]]);
    let mut o = HeOper { params, mcs_nss: u16::from_le_bytes([b[4], b[5]]), ..Default::default() };
    let mut p = 6;
    if params & OPER_VHT_OPER_INFO != 0 {
        o.vht_oper = Some(b.get(p..p + 3)?.try_into().ok()?);
        p += 3;
    }
    if params & OPER_CO_HOSTED_BSS != 0 {
        o.max_coloc_bssid = Some(*b.get(p)?);
        p += 1;
    }
    if params & OPER_6GHZ_OP_INFO != 0 {
        let s = b.get(p..p + 5)?;
        o.oper6 = Some(He6Oper { primary: s[0], control: s[1], ccfs0: s[2], ccfs1: s[3], min_rate: s[4] });
    }
    Some(o)
}

pub fn find_he_oper(ies: &[u8]) -> Option<HeOper> {
    parse_he_oper(find_ext(ies, EXT_HE_OPER)?)
}

/// Body of an HE Operation element for `o` (used by the AP side of the sim).
pub fn he_oper_body(o: &HeOper) -> Vec<u8> {
    let mut v = Vec::new();
    v.extend_from_slice(&o.params.to_le_bytes());
    v.extend_from_slice(&o.mcs_nss.to_le_bytes());
    if let Some(x) = o.vht_oper {
        v.extend_from_slice(&x);
    }
    if let Some(x) = o.max_coloc_bssid {
        v.push(x);
    }
    if let Some(x) = o.oper6 {
        v.extend_from_slice(&[x.primary, x.control, x.ccfs0, x.ccfs1, x.min_rate]);
    }
    v
}

pub fn he_oper_element(o: &HeOper) -> Vec<u8> {
    ext_element(EXT_HE_OPER, &he_oper_body(o))
}

// ---- firmware mapping --------------------------------------------------------

/// `CMD_HE_MCS_BW80/160/8080`: indexes of the `max_nss_mcs` arrays.
pub const CMD_HE_MCS_BW80: usize = 0;
pub const CMD_HE_MCS_BW160: usize = 1;
pub const CMD_HE_MCS_BW8080: usize = 2;

/// `STA_REC_*` tags (mt76_connac_mcu.h `enum STA_REC_*`) and `UNI_BSS_INFO_*`.
pub const STA_REC_HE: u16 = 14;
pub const STA_REC_HE_6G: u16 = 0x17;
pub const STA_REC_HE_V2: u16 = 0x19;
pub const UNI_BSS_INFO_BSS_COLOR: u16 = 4;
pub const UNI_BSS_INFO_HE_BASIC: u16 = 5;

/// `STA_REC_HE_CAP_*` bits of `sta_rec_he.he_cap`.
pub const STA_REC_HE_CAP_HTC: u32 = 1 << 0;
pub const STA_REC_HE_CAP_BQR: u32 = 1 << 1;
pub const STA_REC_HE_CAP_BSR: u32 = 1 << 2;
pub const STA_REC_HE_CAP_OM: u32 = 1 << 3;
pub const STA_REC_HE_CAP_AMSDU_IN_AMPDU: u32 = 1 << 4;
pub const STA_REC_HE_CAP_DUAL_BAND: u32 = 1 << 5;
pub const STA_REC_HE_CAP_LDPC: u32 = 1 << 6;
pub const STA_REC_HE_CAP_TRIG_CQI_FK: u32 = 1 << 7;
pub const STA_REC_HE_CAP_PARTIAL_BW_EXT_RANGE: u32 = 1 << 8;
pub const STA_REC_HE_CAP_LE_EQ_80M_TX_STBC: u32 = 1 << 9;
pub const STA_REC_HE_CAP_LE_EQ_80M_RX_STBC: u32 = 1 << 10;
pub const STA_REC_HE_CAP_GT_80M_TX_STBC: u32 = 1 << 11;
pub const STA_REC_HE_CAP_GT_80M_RX_STBC: u32 = 1 << 12;
pub const STA_REC_HE_CAP_SU_PPDU_1LTF_8US_GI: u32 = 1 << 13;
pub const STA_REC_HE_CAP_SU_MU_PPDU_4LTF_8US_GI: u32 = 1 << 14;
pub const STA_REC_HE_CAP_ER_SU_PPDU_1LTF_8US_GI: u32 = 1 << 15;
pub const STA_REC_HE_CAP_ER_SU_PPDU_4LTF_8US_GI: u32 = 1 << 16;
pub const STA_REC_HE_CAP_NDP_4LTF_3DOT2MS_GI: u32 = 1 << 17;
pub const STA_REC_HE_CAP_BW20_RU242_SUPPORT: u32 = 1 << 18;
pub const STA_REC_HE_CAP_TX_1024QAM_UNDER_RU242: u32 = 1 << 19;
pub const STA_REC_HE_CAP_RX_1024QAM_UNDER_RU242: u32 = 1 << 20;

/// `DEFAULT_HE_PE_DURATION` / `DEFAULT_HE_DURATION_RTS_THRES`.
pub const DEFAULT_HE_PE_DURATION: u8 = 4;
pub const DEFAULT_HE_DURATION_RTS_THRES: u16 = 1023;

fn tlv_hdr(v: &mut Vec<u8>, tag: u16, len: usize) {
    v.extend_from_slice(&tag.to_le_bytes());
    v.extend_from_slice(&(len as u16).to_le_bytes());
}

/// The peer MCS maps `mt76_connac_mcu_sta_he_tlv` selects for the peer's
/// receive bandwidth (`bw160`: `sta->deflink.bandwidth == 160 MHz`).
fn peer_max_nss_mcs(c: &HeCap, bw160: bool) -> [u16; 3] {
    let mut m = [0u16; 3];
    if bw160 {
        if c.phy[0] & PHY0_80P80MHZ_IN_5G != 0 {
            m[CMD_HE_MCS_BW8080] = c.rx_mcs_80p80;
        }
        m[CMD_HE_MCS_BW160] = c.rx_mcs_160;
    }
    m[CMD_HE_MCS_BW80] = c.rx_mcs_80;
    m
}

/// `mt76_connac_mcu_sta_he_tlv`: `struct sta_rec_he` (28 bytes) for the peer's
/// HE capabilities.
pub fn sta_rec_he(peer: &HeCap, bw160: bool) -> Vec<u8> {
    let (m, p) = (&peer.mac, &peer.phy);
    let mut cap = 0u32;
    let mut set = |cond: bool, bit: u32| {
        if cond {
            cap |= bit;
        }
    };
    set(m[0] & MAC0_HTC_HE != 0, STA_REC_HE_CAP_HTC);
    set(m[2] & MAC2_BSR != 0, STA_REC_HE_CAP_BSR);
    set(m[3] & MAC3_OMI_CONTROL != 0, STA_REC_HE_CAP_OM);
    set(m[4] & MAC4_AMSDU_IN_AMPDU != 0, STA_REC_HE_CAP_AMSDU_IN_AMPDU);
    set(m[4] & MAC4_BQR != 0, STA_REC_HE_CAP_BQR);
    set(p[0] & (PHY0_RU_MAPPING_IN_2G | PHY0_RU_MAPPING_IN_5G) != 0, STA_REC_HE_CAP_BW20_RU242_SUPPORT);
    set(p[1] & PHY1_LDPC_CODING_IN_PAYLOAD != 0, STA_REC_HE_CAP_LDPC);
    set(p[1] & PHY1_HE_LTF_AND_GI_0_8US != 0, STA_REC_HE_CAP_SU_PPDU_1LTF_8US_GI);
    set(p[2] & PHY2_NDP_4X_LTF_AND_3_2US != 0, STA_REC_HE_CAP_NDP_4LTF_3DOT2MS_GI);
    set(p[2] & PHY2_STBC_TX_UNDER_80MHZ != 0, STA_REC_HE_CAP_LE_EQ_80M_TX_STBC);
    set(p[2] & PHY2_STBC_RX_UNDER_80MHZ != 0, STA_REC_HE_CAP_LE_EQ_80M_RX_STBC);
    set(p[6] & PHY6_PARTIAL_BW_EXT_RANGE != 0, STA_REC_HE_CAP_PARTIAL_BW_EXT_RANGE);
    set(p[7] & PHY7_SU_MU_PPDU_4XLTF_AND_0_8US_GI != 0, STA_REC_HE_CAP_SU_MU_PPDU_4LTF_8US_GI);
    set(p[7] & PHY7_STBC_TX_ABOVE_80MHZ != 0, STA_REC_HE_CAP_GT_80M_TX_STBC);
    set(p[7] & PHY7_STBC_RX_ABOVE_80MHZ != 0, STA_REC_HE_CAP_GT_80M_RX_STBC);
    set(p[8] & PHY8_ER_SU_PPDU_4XLTF_AND_0_8US_GI != 0, STA_REC_HE_CAP_ER_SU_PPDU_4LTF_8US_GI);
    set(p[8] & PHY8_ER_SU_1XLTF_AND_0_8US_GI != 0, STA_REC_HE_CAP_ER_SU_PPDU_1LTF_8US_GI);
    set(p[9] & PHY9_NON_TRIGGERED_CQI_FEEDBACK != 0, STA_REC_HE_CAP_TRIG_CQI_FK);
    set(p[9] & PHY9_TX_1024_QAM_LESS_THAN_242_TONE_RU != 0, STA_REC_HE_CAP_TX_1024QAM_UNDER_RU242);
    set(p[9] & PHY9_RX_1024_QAM_LESS_THAN_242_TONE_RU != 0, STA_REC_HE_CAP_RX_1024QAM_UNDER_RU242);

    let mcs = peer_max_nss_mcs(peer, bw160);
    let mut o = Vec::with_capacity(28);
    tlv_hdr(&mut o, STA_REC_HE, 28);
    o.extend_from_slice(&cap.to_le_bytes());
    o.push((m[1] & MAC1_TF_MAC_PAD_DUR_MASK) >> MAC1_TF_MAC_PAD_DUR_MASK.trailing_zeros()); // t_frame_dur
    o.push((m[3] & MAC3_MAX_AMPDU_LEN_EXP_MASK) >> MAC3_MAX_AMPDU_LEN_EXP_MASK.trailing_zeros()); // max_ampdu_exp
    o.push((p[0] & PHY0_CHANNEL_WIDTH_SET_MASK) >> 1); // bw_set
    o.push((p[1] & PHY1_DEVICE_CLASS_A) >> PHY1_DEVICE_CLASS_A.trailing_zeros()); // device_class
    o.push(p[3] & PHY3_DCM_MAX_CONST_TX_MASK); // dcm_tx_mode
    o.push((p[3] & PHY3_DCM_MAX_TX_NSS_2) >> PHY3_DCM_MAX_TX_NSS_2.trailing_zeros()); // dcm_tx_max_nss
    o.push((p[3] & PHY3_DCM_MAX_CONST_RX_MASK) >> PHY3_DCM_MAX_CONST_RX_MASK.trailing_zeros()); // dcm_rx_mode
    o.push((p[3] & PHY3_DCM_MAX_RX_NSS_2) >> PHY3_DCM_MAX_RX_NSS_2.trailing_zeros()); // dcm_rx_max_nss
    o.push((p[8] & PHY8_DCM_MAX_RU_MASK) >> PHY8_DCM_MAX_RU_MASK.trailing_zeros()); // dcm_max_ru
    o.push(p[1] & PHY1_PREAMBLE_PUNC_RX_MASK); // punc_pream_rx
    o.push(2); // pkt_ext
    o.push(0); // rsv1
    for x in mcs {
        o.extend_from_slice(&x.to_le_bytes());
    }
    o.extend_from_slice(&[0, 0]); // rsv2
    o
}

/// `mt76_connac_mcu_sta_he_tlv_v2`: `struct sta_rec_he_v2` (28 bytes), the raw
/// MAC and PHY capability bytes of the peer.
pub fn sta_rec_he_v2(peer: &HeCap, bw160: bool) -> Vec<u8> {
    let mut o = Vec::with_capacity(28);
    tlv_hdr(&mut o, STA_REC_HE_V2, 28);
    o.extend_from_slice(&peer.mac);
    o.extend_from_slice(&peer.phy);
    o.push(PHY9_NOMINAL_PKT_PADDING_16US); // pkt_ext
    for x in peer_max_nss_mcs(peer, bw160) {
        o.extend_from_slice(&x.to_le_bytes());
    }
    o
}

/// `STA_REC_HE_6G` (`struct sta_rec_he_6g_capa`, 8 bytes), sent at the ASSOC
/// state on 6 GHz.
pub fn sta_rec_he_6g(capa: u16) -> Vec<u8> {
    let mut o = Vec::with_capacity(8);
    tlv_hdr(&mut o, STA_REC_HE_6G, 8);
    o.extend_from_slice(&capa.to_le_bytes());
    o.extend_from_slice(&[0, 0]);
    o
}

/// The STA_REC TLVs for an HE peer, in the order `mt76_connac_mcu_sta_tlv`
/// adds them (`STA_REC_HE`, `STA_REC_HE_V2`, then `STA_REC_HE_6G` on 6 GHz at
/// the ASSOC state).
pub fn sta_rec_he_tlvs(peer: &HeCap, bw160: bool, six_ghz_assoc_capa: Option<u16>) -> Vec<Vec<u8>> {
    let mut v = alloc::vec![sta_rec_he(peer, bw160), sta_rec_he_v2(peer, bw160)];
    if let Some(c) = six_ghz_assoc_capa {
        v.push(sta_rec_he_6g(c));
    }
    v
}

/// `UNI_BSS_INFO_HE_BASIC` TLV (`struct bss_info_uni_he`, 16 bytes) from the
/// AP's HE Operation and our own transmit MCS maps (`mt76_connac_mcu_uni_bss_he_tlv`).
/// A zero PE duration / RTS threshold takes the defaults.
pub fn bss_info_he(oper: &HeOper, ours: &HeCap) -> Vec<u8> {
    let mut pe = oper.pe_duration();
    if pe == 0 {
        pe = DEFAULT_HE_PE_DURATION;
    }
    let mut rts = oper.rts_threshold();
    if rts == 0 {
        rts = DEFAULT_HE_DURATION_RTS_THRES;
    }
    let mut o = Vec::with_capacity(16);
    tlv_hdr(&mut o, UNI_BSS_INFO_HE_BASIC, 16);
    o.extend_from_slice(&rts.to_le_bytes());
    o.push(pe);
    o.push(0); // su_disable
    o.extend_from_slice(&ours.tx_mcs_80.to_le_bytes());
    o.extend_from_slice(&ours.tx_mcs_160.to_le_bytes());
    o.extend_from_slice(&ours.tx_mcs_80p80.to_le_bytes());
    o.extend_from_slice(&[0, 0]);
    o
}

/// `UNI_BSS_INFO_BSS_COLOR` TLV (`struct bss_info_uni_bss_color`, 8 bytes).
pub fn bss_info_color(enable: bool, color: u8) -> Vec<u8> {
    let mut o = Vec::with_capacity(8);
    tlv_hdr(&mut o, UNI_BSS_INFO_BSS_COLOR, 8);
    o.push(enable as u8);
    o.push(color);
    o.extend_from_slice(&[0, 0]);
    o
}

/// The `BSS_INFO_UPDATE` message of `mt76_connac_mcu_uni_add_bss` for an HE
/// BSS (28 bytes): header (`bss_idx`), HE basic TLV, BSS color TLV. `enable`
/// false leaves the color off, as on teardown.
pub fn bss_info_he_req(bss_idx: u8, oper: &HeOper, ours: &HeCap, enable: bool) -> Vec<u8> {
    let on = enable && oper.bss_color().is_some();
    let color = ((oper.params & OPER_BSS_COLOR_MASK) >> OPER_BSS_COLOR_OFFSET) as u8;
    let mut o = alloc::vec![bss_idx, 0, 0, 0];
    o.extend_from_slice(&bss_info_he(oper, ours));
    o.extend_from_slice(&bss_info_color(on, if enable { color } else { 0 }));
    o
}
