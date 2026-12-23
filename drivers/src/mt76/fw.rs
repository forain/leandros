// SPDX-License-Identifier: BSD-3-Clause-Clear
//! MT7921 firmware file parsers: the patch header and the RAM-code region
//! trailer. Hardware independent and host tested (drivers/mt7921-tests).
//!
//! Translated from the structure layouts and the download loops of Linux's
//! drivers/net/wireless/mediatek/mt76/mt76_connac_mcu.{h,c}
//! (`struct mt76_connac2_patch_hdr`, `mt76_connac2_patch_sec`,
//! `mt76_connac2_fw_trailer`, `mt76_connac2_fw_region`,
//! `mt76_connac2_load_patch`, `mt76_connac2_load_ram`) and
//! mt7921/mcu.c (`mt7921_load_clc`).
//!
//! Copyright (C) MediaTek Inc., Lorenzo Bianconi. Licensed under the Clear BSD
//! License (BSD-3-Clause-Clear): the full notice, conditions and disclaimer
//! are in drivers/src/mt76/LICENSE.mt76 and apply to this file.
//!
//! Patch file (`WIFI_MT7961_patch_mcu_1_2_hdr.bin`), big endian: a 96-byte
//! header (build date [16], platform [4], hw/sw version, patch version,
//! checksum, then a 64-byte descriptor whose `n_region` counts the sections),
//! `n_region` 64-byte section descriptors, and the section data they point to.
//!
//! RAM file (`WIFI_RAM_CODE_MT7961_1.bin`), little endian: region data back to
//! back from offset 0, then `n_region` 40-byte region descriptors, then a
//! 36-byte trailer at the very end of the file. A region's data offset is the
//! sum of the lengths of the regions before it, downloadable or not.
//!
//! Nothing is copied: sections and regions are ranges into the file buffer.

use alloc::string::String;
use alloc::vec::Vec;

pub const PATCH_HDR_LEN: usize = 96;
pub const PATCH_SEC_LEN: usize = 64;
pub const FW_TRAILER_LEN: usize = 36;
pub const FW_REGION_LEN: usize = 40;

pub const PATCH_SEC_TYPE_MASK: u32 = 0x0000_ffff;
pub const PATCH_SEC_TYPE_INFO: u32 = 0x2;
pub const PATCH_SEC_ENC_TYPE_SHIFT: u32 = 24;
pub const PATCH_SEC_ENC_TYPE_PLAIN: u32 = 0x00;
pub const PATCH_SEC_ENC_TYPE_AES: u32 = 0x01;
pub const PATCH_SEC_ENC_TYPE_SCRAMBLE: u32 = 0x02;
pub const PATCH_SEC_ENC_AES_KEY_MASK: u32 = 0xff;
pub const PATCH_SEC_ENC_SCRAMBLE_INFO_MASK: u32 = 0xffff;

pub const FW_FEATURE_SET_ENCRYPT: u8 = 1 << 0;
pub const FW_FEATURE_SET_KEY_IDX_MASK: u8 = 0b0000_0110;
pub const FW_FEATURE_SET_KEY_IDX_SHIFT: u32 = 1;
pub const FW_FEATURE_ENCRY_MODE: u8 = 1 << 4;
pub const FW_FEATURE_OVERRIDE_ADDR: u8 = 1 << 5;
pub const FW_FEATURE_NON_DL: u8 = 1 << 6;
/// `region.type` of the country-list (CLC) blob carried in the RAM file.
pub const FW_TYPE_CLC: u8 = 0x2;

#[derive(Debug, PartialEq, Eq)]
pub enum FwError {
    /// The file is shorter than a header/trailer/descriptor table needs.
    Truncated,
    /// A section/region points outside the file, or a count is absurd.
    Range,
    /// A patch section descriptor is not of type INFO.
    SectionType(u32),
}

fn be32(d: &[u8], o: usize) -> u32 {
    u32::from_be_bytes([d[o], d[o + 1], d[o + 2], d[o + 3]])
}
fn le32(d: &[u8], o: usize) -> u32 {
    u32::from_le_bytes([d[o], d[o + 1], d[o + 2], d[o + 3]])
}

/// Printable-ASCII prefix of a fixed-width field (ends at the first NUL or other control byte).
fn cstr(b: &[u8]) -> String {
    b.iter().take_while(|&&c| (0x20..0x7f).contains(&c)).map(|&c| c as char).collect()
}

/// Encryption of a patch section (`sec_info` = `info.sec_key_idx`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PatchEnc {
    Plain,
    /// AES with the given key index.
    Aes(u8),
    /// Scrambled with the given key info.
    Scramble(u16),
    Unknown(u8),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PatchSection {
    pub sec_type: u32,
    pub offs: u32,
    pub size: u32,
    /// Device address the section is downloaded to.
    pub addr: u32,
    pub len: u32,
    /// Raw `info.sec_key_idx`.
    pub sec_info: u32,
    pub align_len: u32,
}

impl PatchSection {
    pub fn enc(&self) -> PatchEnc {
        match (self.sec_info >> PATCH_SEC_ENC_TYPE_SHIFT) & 0xff {
            PATCH_SEC_ENC_TYPE_PLAIN => PatchEnc::Plain,
            PATCH_SEC_ENC_TYPE_AES => PatchEnc::Aes((self.sec_info & PATCH_SEC_ENC_AES_KEY_MASK) as u8),
            PATCH_SEC_ENC_TYPE_SCRAMBLE => PatchEnc::Scramble((self.sec_info & PATCH_SEC_ENC_SCRAMBLE_INFO_MASK) as u16),
            t => PatchEnc::Unknown(t as u8),
        }
    }
    /// Range of the section data in the file.
    pub fn data(&self) -> core::ops::Range<usize> {
        self.offs as usize..self.offs as usize + self.size as usize
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Patch {
    pub build_date: String,
    pub platform: String,
    pub hw_sw_ver: u32,
    pub patch_ver: u32,
    pub checksum: u16,
    pub desc_patch_ver: u32,
    pub subsys: u32,
    pub feature: u32,
    pub crc: u32,
    pub sections: Vec<PatchSection>,
}

/// Parse a patch file (`mt76_connac2_load_patch`).
pub fn parse_patch(d: &[u8]) -> Result<Patch, FwError> {
    if d.len() < PATCH_HDR_LEN {
        return Err(FwError::Truncated);
    }
    let n = be32(d, 32 + 12) as usize;
    if n > (d.len() - PATCH_HDR_LEN) / PATCH_SEC_LEN {
        return Err(if n > 0x1000 { FwError::Range } else { FwError::Truncated });
    }
    let mut sections = Vec::with_capacity(n);
    for i in 0..n {
        let s = PATCH_HDR_LEN + i * PATCH_SEC_LEN;
        let sec_type = be32(d, s);
        if sec_type & PATCH_SEC_TYPE_MASK != PATCH_SEC_TYPE_INFO {
            return Err(FwError::SectionType(sec_type));
        }
        let sec = PatchSection {
            sec_type,
            offs: be32(d, s + 4),
            size: be32(d, s + 8),
            addr: be32(d, s + 12),
            len: be32(d, s + 16),
            sec_info: be32(d, s + 20),
            align_len: be32(d, s + 24),
        };
        let end = (sec.offs as u64) + (sec.size as u64);
        if end > d.len() as u64 {
            return Err(FwError::Range);
        }
        sections.push(sec);
    }
    Ok(Patch {
        build_date: cstr(&d[0..16]),
        platform: cstr(&d[16..20]),
        hw_sw_ver: be32(d, 20),
        patch_ver: be32(d, 24),
        checksum: u16::from_be_bytes([d[28], d[29]]),
        desc_patch_ver: be32(d, 32),
        subsys: be32(d, 36),
        feature: be32(d, 40),
        crc: be32(d, 48),
        sections,
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RamRegion {
    pub decomp_crc: u32,
    pub decomp_len: u32,
    pub decomp_blk_sz: u32,
    pub addr: u32,
    pub len: u32,
    pub feature_set: u8,
    pub kind: u8,
    /// Offset of the region's data in the file.
    pub offset: usize,
}

impl RamRegion {
    /// Regions with `NON_DL` are carried in the file but never downloaded (CLC).
    pub fn downloadable(&self) -> bool {
        self.feature_set & FW_FEATURE_NON_DL == 0
    }
    pub fn encrypted(&self) -> bool {
        self.feature_set & FW_FEATURE_SET_ENCRYPT != 0
    }
    pub fn key_idx(&self) -> u8 {
        (self.feature_set & FW_FEATURE_SET_KEY_IDX_MASK) >> FW_FEATURE_SET_KEY_IDX_SHIFT
    }
    pub fn override_addr(&self) -> bool {
        self.feature_set & FW_FEATURE_OVERRIDE_ADDR != 0
    }
    pub fn is_clc(&self) -> bool {
        self.kind == FW_TYPE_CLC
    }
    pub fn data(&self) -> core::ops::Range<usize> {
        self.offset..self.offset + self.len as usize
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RamCode {
    pub chip_id: u8,
    pub eco_code: u8,
    pub format_ver: u8,
    pub format_flag: u8,
    pub fw_ver: String,
    pub build_date: String,
    pub crc: u32,
    pub regions: Vec<RamRegion>,
}

impl RamCode {
    /// The country-list blob (`mt7921_load_clc`), if the file carries one.
    pub fn clc(&self) -> Option<&RamRegion> {
        self.regions.iter().find(|r| r.is_clc() && !r.downloadable())
    }
}

/// Parse a RAM-code file (`mt76_connac2_load_ram`).
pub fn parse_ram(d: &[u8]) -> Result<RamCode, FwError> {
    if d.len() < FW_TRAILER_LEN {
        return Err(FwError::Truncated);
    }
    let t = d.len() - FW_TRAILER_LEN;
    let n = d[t + 2] as usize;
    let table = n * FW_REGION_LEN;
    if table > t {
        return Err(FwError::Truncated);
    }
    let first = t - table;
    let mut regions = Vec::with_capacity(n);
    let mut offset = 0usize;
    for i in 0..n {
        let r = first + i * FW_REGION_LEN;
        let region = RamRegion {
            decomp_crc: le32(d, r),
            decomp_len: le32(d, r + 4),
            decomp_blk_sz: le32(d, r + 8),
            addr: le32(d, r + 16),
            len: le32(d, r + 20),
            feature_set: d[r + 24],
            kind: d[r + 25],
            offset,
        };
        offset = offset.checked_add(region.len as usize).ok_or(FwError::Range)?;
        if offset > first {
            return Err(FwError::Range);
        }
        regions.push(region);
    }
    Ok(RamCode {
        chip_id: d[t],
        eco_code: d[t + 1],
        format_ver: d[t + 3],
        format_flag: d[t + 4],
        fw_ver: cstr(&d[t + 7..t + 17]),
        build_date: cstr(&d[t + 17..t + 32]),
        crc: le32(d, t + 32),
        regions,
    })
}

// ---- country list (CLC) ------------------------------------------------------------

/// `enum { MT7921_CLC_POWER, MT7921_CLC_CHAN, MT7921_CLC_MAX_NUM }`.
pub const CLC_POWER: u8 = 0;
pub const CLC_MAX_NUM: u8 = 2;
const CLC_HDR_LEN: usize = 16;
const CLC_RULE_HDR_LEN: usize = 6;

/// One `struct mt7921_clc`: a list of per-country rules.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClcList<'a> {
    pub idx: u8,
    /// `type`: bit 0 is the chip package the power list is for.
    pub kind: u8,
    pub data: &'a [u8],
}

/// One `struct mt7921_clc_rule`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClcRule<'a> {
    pub alpha2: [u8; 2],
    pub kind: [u8; 2],
    pub data: &'a [u8],
}

/// The lists in the RAM file's CLC region. Ends at the first length that does not fit.
pub fn clc_lists(blob: &[u8]) -> impl Iterator<Item = ClcList<'_>> {
    let mut rest = blob;
    core::iter::from_fn(move || {
        if rest.len() < CLC_HDR_LEN {
            return None;
        }
        let len = le32(rest, 0) as usize;
        if len < CLC_HDR_LEN || len > rest.len() {
            return None;
        }
        let (l, r) = rest.split_at(len);
        rest = r;
        Some(ClcList { idx: l[4], kind: l[7], data: &l[CLC_HDR_LEN..] })
    })
}

/// The rules of one list (`__mt7921_mcu_set_clc`: the last 16 bytes or fewer are padding).
pub fn clc_rules(data: &[u8]) -> impl Iterator<Item = ClcRule<'_>> {
    let mut rest = data;
    core::iter::from_fn(move || {
        if rest.len() <= 16 {
            return None;
        }
        let end = CLC_RULE_HDR_LEN + u16::from_le_bytes([rest[4], rest[5]]) as usize;
        if end > rest.len() {
            return None;
        }
        let (r, more) = rest.split_at(end);
        rest = more;
        Some(ClcRule { alpha2: [r[0], r[1]], kind: [r[2], r[3]], data: &r[CLC_RULE_HDR_LEN..] })
    })
}
