//! FAT12/16/32: boot sector and geometry, FAT table, directories with long and 8.3 names.
//!
//! The type is decided by the BPB (16-bit FAT size 0 = FAT32) and, for the other two, by the cluster count
//! (below 4085 = FAT12), never by the label text in the boot sector.
use crate::dev::BlockDev;
use crate::entry::*;
use crate::error::{Error, Result};
use crate::name::cp437_to_utf16;
use crate::stream::*;
use crate::time::fat_time;
use crate::util::*;
use alloc::vec::Vec;

/// Largest directory: 2 MiB = 65 536 slots.
pub const FAT_DIR_CAP: u64 = 2 * 1024 * 1024;
/// Largest file the format can hold.
pub const FAT_MAX_FILE: u64 = 0xffff_ffff;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FatType {
    Fat12,
    Fat16,
    Fat32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FatGeometry {
    pub fat_type: FatType,
    pub bytes_per_sector: u32,
    pub sectors_per_cluster: u32,
    pub reserved_sectors: u32,
    pub num_fats: u32,
    pub fat_sectors: u32,
    pub root_entries: u32,
    pub total_sectors: u64,
    pub media: u8,
    /// Usable clusters (numbers 2 .. count+1); already clamped to what the FAT table can hold.
    pub cluster_count: u32,
    /// FAT32: first cluster of the root directory (0 otherwise).
    pub root_cluster: u32,
    /// FAT32 only: sector of the FSInfo block, when the boot sector points inside the reserved area.
    pub fsinfo_sector: Option<u32>,
    /// Which FAT copy is read (0 unless FAT32 mirroring is turned off).
    pub active_fat: u32,
    /// All FAT copies are kept equal (false: FAT32 with mirroring turned off, only the active copy counts).
    pub mirrored: bool,
    /// Byte offsets from the start of the volume.
    pub fat_off: u64,
    pub root_off: u64,
    pub root_bytes: u64,
    pub data_off: u64,
    pub volume_id: u32,
}

impl FatGeometry {
    pub fn cluster_bytes(&self) -> u64 {
        self.bytes_per_sector as u64 * self.sectors_per_cluster as u64
    }
    pub fn fat_bytes(&self) -> u64 {
        self.fat_sectors as u64 * self.bytes_per_sector as u64
    }

    /// Check the boot sector (`b` = at least the first 512 bytes) against the device size in bytes.
    pub fn parse(b: &[u8], dev_len: u64) -> Result<FatGeometry> {
        if b.len() < 512 {
            return Err(Error::Short);
        }
        let j = byte(b, 0);
        if (j != 0xeb && j != 0xe9) || u16le(b, 510) != 0xaa55 {
            return Err(Error::BadMagic);
        }
        let bps = u16le(b, 11) as u32;
        if !matches!(bps, 512 | 1024 | 2048 | 4096) {
            return Err(Error::BadField("bytes per sector"));
        }
        let spc = byte(b, 13) as u32;
        if spc == 0 || spc > 128 || !spc.is_power_of_two() {
            return Err(Error::BadField("sectors per cluster"));
        }
        let reserved = u16le(b, 14) as u32;
        if reserved == 0 {
            return Err(Error::BadField("reserved sectors"));
        }
        let nfats = byte(b, 16) as u32;
        if nfats == 0 || nfats > 2 {
            return Err(Error::BadField("number of FATs"));
        }
        let root_entries = u16le(b, 17) as u32;
        let tot16 = u16le(b, 19) as u64;
        let media = byte(b, 21);
        if media != 0xf0 && media < 0xf8 {
            return Err(Error::BadField("media byte"));
        }
        let fatsz16 = u16le(b, 22) as u32;
        let tot32 = u32le(b, 32) as u64;
        let is32 = fatsz16 == 0;
        let fat_sectors = if is32 { u32le(b, 36) } else { fatsz16 };
        if fat_sectors == 0 {
            return Err(Error::BadField("FAT size"));
        }
        let total = if tot16 != 0 { tot16 } else { tot32 };
        if total == 0 {
            return Err(Error::BadField("total sectors"));
        }
        if total.checked_mul(bps as u64).map_or(true, |t| t > dev_len) {
            return Err(Error::BadField("volume larger than the device"));
        }
        let (mut active_fat, mut root_cluster, mut fsinfo, vid);
        active_fat = 0u32;
        let mut mirrored = true;
        root_cluster = 0u32;
        fsinfo = None;
        if is32 {
            if root_entries != 0 {
                return Err(Error::BadField("FAT32 root entries"));
            }
            if u16le(b, 42) != 0 {
                return Err(Error::Unsupported("FAT32 version"));
            }
            let flags = u16le(b, 40);
            if flags & 0x80 != 0 {
                mirrored = false;
                active_fat = (flags & 0xf) as u32;
                if active_fat >= nfats {
                    return Err(Error::BadField("active FAT"));
                }
            }
            root_cluster = u32le(b, 44);
            let fi = u16le(b, 48) as u32;
            if fi >= 1 && fi < reserved && fi != 0xffff {
                fsinfo = Some(fi);
            }
            vid = u32le(b, 67);
        } else {
            if root_entries == 0 {
                return Err(Error::BadField("root entries"));
            }
            vid = u32le(b, 39);
        }
        let root_sectors = (root_entries as u64 * 32).div_ceil(bps as u64);
        let fats_sectors = nfats as u64 * fat_sectors as u64;
        let data_sector = reserved as u64 + fats_sectors + root_sectors;
        if data_sector >= total {
            return Err(Error::BadField("no data area"));
        }
        let mut count = (total - data_sector) / spc as u64;
        let fat_bytes = fat_sectors as u64 * bps as u64;
        // what the table can address, and the format limit
        let (ftype, cap) = if is32 {
            (FatType::Fat32, core::cmp::min((fat_bytes / 4).saturating_sub(2), 0x0fff_fff4))
        } else if count < 4085 {
            (FatType::Fat12, core::cmp::min(((fat_bytes * 2).saturating_sub(1) / 3).saturating_sub(2), 4084))
        } else {
            (FatType::Fat16, core::cmp::min((fat_bytes / 2).saturating_sub(2), 65524))
        };
        count = core::cmp::min(count, cap);
        if count == 0 {
            return Err(Error::BadField("no clusters"));
        }
        if is32 && !(root_cluster >= 2 && (root_cluster as u64) < count + 2) {
            return Err(Error::BadField("root cluster"));
        }
        let bpsl = bps as u64;
        let fat_off = (reserved as u64 + active_fat as u64 * fat_sectors as u64) * bpsl;
        let root_off = (reserved as u64 + fats_sectors) * bpsl;
        Ok(FatGeometry {
            fat_type: ftype,
            bytes_per_sector: bps,
            sectors_per_cluster: spc,
            reserved_sectors: reserved,
            num_fats: nfats,
            fat_sectors,
            root_entries,
            total_sectors: total,
            media,
            cluster_count: count as u32,
            root_cluster,
            fsinfo_sector: fsinfo,
            active_fat,
            mirrored,
            fat_off,
            root_off,
            root_bytes: root_entries as u64 * 32,
            data_off: data_sector * bpsl,
            volume_id: vid,
        })
    }
}

/// FSInfo block hints (not trusted: a value above the cluster count is dropped).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct FsInfo {
    pub free_clusters: Option<u32>,
    pub next_free: Option<u32>,
}

pub struct FatVolume<D: BlockDev> {
    dev: D,
    g: FatGeometry,
}

impl<D: BlockDev> FatVolume<D> {
    pub fn open(dev: D) -> Result<Self> {
        Self::open_on(dev, 512)
    }
    /// `device_sector` = logical sector size of the device: a file system with a smaller sector is refused.
    pub fn open_on(dev: D, device_sector: u32) -> Result<Self> {
        let mut b = [0u8; 512];
        if dev.len_bytes() < 512 {
            return Err(Error::Short);
        }
        dev.read_at(0, &mut b)?;
        let g = FatGeometry::parse(&b, dev.len_bytes())?;
        if g.bytes_per_sector < device_sector {
            return Err(Error::BadField("sector size below the device's"));
        }
        Ok(FatVolume { dev, g })
    }
    pub fn geometry(&self) -> &FatGeometry {
        &self.g
    }
    pub fn into_dev(self) -> D {
        self.dev
    }
    pub fn fat_type(&self) -> FatType {
        self.g.fat_type
    }

    /// Root directory stream.
    pub fn root(&self) -> Stream {
        match self.g.fat_type {
            FatType::Fat32 => Stream {
                storage: Storage::Chain { start: self.g.root_cluster, nfc: false },
                len: u64::MAX,
                valid: u64::MAX,
            },
            _ => Stream { storage: Storage::Fixed { off: self.g.root_off }, len: self.g.root_bytes, valid: self.g.root_bytes },
        }
    }
    /// Stream of a directory entry that is a directory (start cluster 0 = the root, as in `..` entries).
    pub fn dir_stream(&self, e: &DirEntry) -> Result<Stream> {
        if !e.is_dir {
            return Err(Error::BadField("not a directory"));
        }
        if e.first_cluster == 0 {
            return Ok(self.root());
        }
        check_cluster(self, e.first_cluster)?;
        Ok(Stream { storage: Storage::Chain { start: e.first_cluster, nfc: false }, len: u64::MAX, valid: u64::MAX })
    }
    /// Stream of a file entry (size from the entry).
    pub fn file_stream(&self, e: &DirEntry) -> Stream {
        Stream { storage: Storage::Chain { start: e.first_cluster, nfc: false }, len: e.size, valid: e.size }
    }
    pub fn read(&self, s: &Stream, off: u64, buf: &mut [u8]) -> Result<usize> {
        // an empty file has no cluster
        if s.len == 0 {
            return Ok(0);
        }
        read_stream(self, s, off, buf)
    }
    /// Like `read`, with a position hint that makes sequential reads O(1) per call.
    pub fn read_hint(&self, s: &Stream, off: u64, buf: &mut [u8], hint: &mut Hint) -> Result<usize> {
        if s.len == 0 {
            return Ok(0);
        }
        read_stream_hint(self, s, off, buf, hint)
    }
    pub fn read_dir<'a>(&'a self, dir: &Stream) -> FatDirIter<'a, D> {
        FatDirIter { slots: Slots::new(self, *dir), lfn: Lfn::default(), fat32: self.g.fat_type == FatType::Fat32, fused: false }
    }
    /// The directory whose clusters are `ext` (see `Slots::over`).
    pub fn read_dir_over<'a>(&'a self, ext: &'a ExtMap) -> FatDirIter<'a, D> {
        FatDirIter { slots: Slots::over(self, ext), lfn: Lfn::default(), fat32: self.g.fat_type == FatType::Fat32, fused: false }
    }
    /// Case-insensitive lookup in one directory.
    pub fn lookup(&self, dir: &Stream, name: &[u16]) -> Result<Option<DirEntry>> {
        for e in self.read_dir(dir) {
            let e = e?;
            if crate::name::names_equal_fold(&e.name, name) {
                return Ok(Some(e));
            }
        }
        Ok(None)
    }
    /// Volume label from the root directory (8.3 form, trailing spaces removed), if there is one.
    pub fn label(&self) -> Result<Option<Vec<u16>>> {
        let mut s = Slots::new(self, self.root());
        while let Some((_, b)) = s.next_slot()? {
            let t = byte(&b, 0);
            if t == 0 {
                break;
            }
            if t != 0xe5 && byte(&b, 11) & 0x3f == 0x08 {
                let mut v: Vec<u16> = b[..11].iter().map(|c| cp437_to_utf16(*c)).collect();
                while v.last() == Some(&0x20) {
                    v.pop();
                }
                return Ok(Some(v));
            }
        }
        Ok(None)
    }
    /// FSInfo hints of a FAT32 volume, validated.
    pub fn fsinfo(&self) -> Result<Option<FsInfo>> {
        let sec = match self.g.fsinfo_sector {
            Some(s) if self.g.fat_type == FatType::Fat32 => s,
            _ => return Ok(None),
        };
        let mut b = [0u8; 512];
        self.dev.read_at(sec as u64 * self.g.bytes_per_sector as u64, &mut b)?;
        if u32le(&b, 0) != 0x4161_5252 || u32le(&b, 484) != 0x6141_7272 || u32le(&b, 508) != 0xaa55_0000 {
            return Ok(None);
        }
        let ok = |v: u32| if v >= 2 && (v as u64) < self.g.cluster_count as u64 + 2 { Some(v) } else { None };
        let free = u32le(&b, 488);
        Ok(Some(FsInfo {
            free_clusters: if (free as u64) <= self.g.cluster_count as u64 { Some(free) } else { None },
            next_free: ok(u32le(&b, 492)),
        }))
    }
    /// Count free clusters by walking the whole FAT (bounded by the cluster count).
    pub fn count_free(&self) -> Result<u32> {
        let mut n = 0u32;
        for c in 2..self.g.cluster_count + 2 {
            if self.fat_next(c)? == Fat::Free {
                n += 1;
            }
        }
        Ok(n)
    }
}

impl<D: BlockDev> Volume for FatVolume<D> {
    type Dev = D;
    fn dev(&self) -> &D {
        &self.dev
    }
    fn cluster_count(&self) -> u32 {
        self.g.cluster_count
    }
    fn cluster_size(&self) -> u64 {
        self.g.cluster_bytes()
    }
    fn cluster_off(&self, c: u32) -> Result<u64> {
        check_cluster(self, c)?;
        Ok(self.g.data_off + (c as u64 - 2) * self.g.cluster_bytes())
    }
    fn dir_cap(&self) -> u64 {
        FAT_DIR_CAP
    }
    fn fat_next(&self, c: u32) -> Result<Fat> {
        if (c as u64) >= self.g.cluster_count as u64 + 2 {
            return Err(Error::BadCluster(c));
        }
        let (bytes, mask): (u64, u32) = match self.g.fat_type {
            FatType::Fat12 => (2, 0xfff),
            FatType::Fat16 => (2, 0xffff),
            FatType::Fat32 => (4, 0x0fff_ffff),
        };
        let off = match self.g.fat_type {
            FatType::Fat12 => c as u64 + c as u64 / 2,
            FatType::Fat16 => c as u64 * 2,
            FatType::Fat32 => c as u64 * 4,
        };
        let width = if self.g.fat_type == FatType::Fat12 { 2 } else { bytes };
        if off + width > self.g.fat_bytes() {
            return Err(Error::BadCluster(c));
        }
        let mut b = [0u8; 4];
        self.dev.read_at(self.g.fat_off + off, b.get_mut(..width as usize).ok_or(Error::Io)?)?;
        let v = match self.g.fat_type {
            FatType::Fat12 => {
                let w = u16le(&b, 0) as u32;
                if c & 1 == 0 {
                    w & 0xfff
                } else {
                    w >> 4
                }
            }
            FatType::Fat16 => u16le(&b, 0) as u32,
            FatType::Fat32 => u32le(&b, 0) & mask,
        };
        let (bad, eoc) = match self.g.fat_type {
            FatType::Fat12 => (0xff7, 0xff8),
            FatType::Fat16 => (0xfff7, 0xfff8),
            FatType::Fat32 => (0x0fff_fff7, 0x0fff_fff8),
        };
        Ok(if v == 0 {
            Fat::Free
        } else if v == bad {
            Fat::Bad
        } else if v >= eoc {
            Fat::End
        } else {
            Fat::Next(v)
        })
    }
}

/// Checksum of the 11 bytes of an 8.3 name, as stored in long-name slots.
pub fn short_checksum(name11: &[u8; 11]) -> u8 {
    let mut s = 0u8;
    for &c in name11 {
        s = (s >> 1).wrapping_add((s & 1) << 7).wrapping_add(c);
    }
    s
}

/// Decode an 8.3 entry name: cp437, 0x05 for 0xE5, NT lower-case bits (`nt` = entry byte 12).
pub fn decode_short(n: &[u8; 11], nt: u8) -> Vec<u16> {
    let mut out = Vec::with_capacity(12);
    let mut base_len = 8;
    while base_len > 0 && n[base_len - 1] == b' ' {
        base_len -= 1;
    }
    let mut ext_len = 3;
    while ext_len > 0 && n[8 + ext_len - 1] == b' ' {
        ext_len -= 1;
    }
    let conv = |c: u8, lower: bool, first: bool| -> u16 {
        let c = if first && c == 0x05 { 0xe5 } else { c };
        let c = if lower && c.is_ascii_uppercase() { c + 32 } else { c };
        cp437_to_utf16(c)
    };
    for (i, &c) in n[..base_len].iter().enumerate() {
        out.push(conv(c, nt & 0x08 != 0, i == 0));
    }
    if ext_len > 0 {
        out.push(b'.' as u16);
        for &c in &n[8..8 + ext_len] {
            out.push(conv(c, nt & 0x10 != 0, false));
        }
    }
    out
}

#[derive(Default)]
struct Lfn {
    active: bool,
    total: u8,
    expect: u8,
    sum: u8,
    buf: Option<[u16; 260]>,
    first_pos: u64,
    slots: u32,
}

impl Lfn {
    fn reset(&mut self) {
        self.active = false;
        self.slots = 0;
    }
    fn feed(&mut self, pos: u64, b: &[u8; 32]) {
        let seq = b[0];
        let n = seq & 0x3f;
        let last = seq & 0x40 != 0;
        // type byte and cluster field must be zero
        if b[12] != 0 || b[26] != 0 || b[27] != 0 || n == 0 || n > 20 {
            self.reset();
            return;
        }
        if last {
            self.active = true;
            self.total = n;
            self.expect = n;
            self.sum = b[13];
            self.first_pos = pos;
            self.slots = 0;
            self.buf = Some([0xffff; 260]);
        } else if !self.active || n + 1 != self.expect || b[13] != self.sum {
            self.reset();
            return;
        }
        self.expect = n;
        self.slots += 1;
        let base = (n as usize - 1) * 13;
        if let Some(buf) = self.buf.as_mut() {
            let offs = [1usize, 3, 5, 7, 9, 14, 16, 18, 20, 22, 24, 28, 30];
            for (i, o) in offs.iter().enumerate() {
                if let Some(slot) = buf.get_mut(base + i) {
                    *slot = u16le(b, *o);
                }
            }
        }
    }
    /// Limitation: a name with an unpaired UTF-16 surrogate is accepted here as raw u16 units, but it has no UTF-8
    /// spelling. It is listed with U+FFFD in its place and cannot be found by that spelling (the replacement character).
    /// The assembled name for a short entry with checksum `sum`, when the run is complete and consistent.
    fn take(&mut self, sum: u8) -> Option<(Vec<u16>, u64, u32)> {
        let ok = self.active && self.expect == 1 && self.sum == sum;
        let res = if ok {
            let buf = self.buf.as_ref()?;
            let n = self.total as usize * 13;
            let s = buf.get(..n)?;
            let end = s.iter().position(|c| *c == 0).unwrap_or(n);
            // after the terminator only 0xFFFF padding is allowed; some writers pad with 0x0000
            let pad_ok = s.get(end + 1..).map_or(true, |t| t.iter().all(|c| *c == 0xffff || *c == 0));
            let name = s.get(..end)?;
            if pad_ok && !name.is_empty() && name.len() <= 255 {
                Some((name.to_vec(), self.first_pos, self.slots))
            } else {
                None
            }
        } else {
            None
        };
        self.reset();
        res
    }
}

pub struct FatDirIter<'a, D: BlockDev> {
    slots: Slots<'a, FatVolume<D>>,
    lfn: Lfn,
    fat32: bool,
    fused: bool,
}

impl<'a, D: BlockDev> FatDirIter<'a, D> {
    fn step(&mut self) -> Result<Option<DirEntry>> {
        let fat32 = self.fat32;
        loop {
            let (pos, b) = match self.slots.next_slot()? {
                Some(x) => x,
                None => return Ok(None),
            };
            let t = b[0];
            if t == 0x00 {
                return Ok(None);
            }
            let attr = b[11];
            if t == 0xe5 {
                self.lfn.reset();
                continue;
            }
            if attr & 0x3f == 0x0f {
                self.lfn.feed(pos, &b);
                continue;
            }
            if attr & 0x08 != 0 {
                // volume label (a directory with the bit set is not valid either)
                self.lfn.reset();
                continue;
            }
            let mut short = [0u8; 11];
            short.copy_from_slice(&b[..11]);
            if short.iter().all(|c| *c == b' ') {
                self.lfn.reset();
                continue;
            }
            let sum = short_checksum(&short);
            let (name, long, first_pos, slots) = match self.lfn.take(sum) {
                Some((n, fp, cnt)) => (n, true, fp, cnt + 1),
                None => (decode_short(&short, b[12]), false, pos, 1),
            };
            let hi = if fat32 { u16le(&b, 20) as u32 } else { 0 };
            let size = u32le(&b, 28) as u64;
            return Ok(Some(DirEntry {
                name,
                short: Some(short),
                long,
                attr: attr as u16,
                is_dir: attr & 0x10 != 0,
                size,
                valid_len: size,
                first_cluster: u16le(&b, 26) as u32 | hi << 16,
                no_fat_chain: false,
                ctime: fat_time(u16le(&b, 16), u16le(&b, 14), b[13]),
                mtime: fat_time(u16le(&b, 24), u16le(&b, 22), 0),
                atime: fat_time(u16le(&b, 18), 0, 0),
                pos,
                first_pos,
                slots,
                slot: (self.slots.index() + 1).saturating_sub(slots),
            }));
        }
    }
}

impl<'a, D: BlockDev> Iterator for FatDirIter<'a, D> {
    type Item = Result<DirEntry>;
    fn next(&mut self) -> Option<Self::Item> {
        if self.fused {
            return None;
        }
        match self.step() {
            Ok(Some(e)) => Some(Ok(e)),
            Ok(None) => {
                self.fused = true;
                None
            }
            Err(e) => {
                self.fused = true;
                Some(Err(e))
            }
        }
    }
}
