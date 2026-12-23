//! exFAT: boot region and checksum, geometry, allocation bitmap, upcase table, directory entry sets.
use crate::dev::BlockDev;
use crate::entry::*;
use crate::error::{Error, Result};
use crate::name::{fold, names_equal_fold};
use crate::stream::*;
use crate::time::exfat_time;
use crate::util::*;
use alloc::vec::Vec;

/// Largest directory read: 256 MiB.
pub const EXFAT_DIR_CAP: u64 = 256 * 1024 * 1024;
/// Largest upcase table: 64 Ki characters.
pub const UPCASE_MAX_BYTES: u64 = 131072;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExfatGeometry {
    pub bytes_per_sector: u32,
    pub sector_shift: u32,
    pub cluster_shift: u32, // sectors per cluster, as a shift
    pub cluster_size: u64,
    pub num_fats: u32,
    pub flags: u16,
    /// Byte offset of the FAT that is read (the active one when there are two).
    pub fat_off: u64,
    pub fat_bytes: u64,
    pub heap_off: u64,
    pub cluster_count: u32,
    pub root_cluster: u32,
    pub volume_sectors: u64,
    pub serial: u32,
    pub revision: u16,
    pub percent_in_use: u8,
}

impl ExfatGeometry {
    /// Check the main boot sector (`b` = at least 512 bytes) against the device size. Does not verify the checksum.
    pub fn parse(b: &[u8], dev_len: u64) -> Result<ExfatGeometry> {
        if b.len() < 512 {
            return Err(Error::Short);
        }
        if b.get(3..11) != Some(b"EXFAT   ") || u16le(b, 510) != 0xaa55 {
            return Err(Error::BadMagic);
        }
        if b.get(11..64).map_or(true, |z| z.iter().any(|x| *x != 0)) {
            return Err(Error::BadField("must-be-zero area"));
        }
        let revision = u16le(b, 104);
        if revision >> 8 != 1 {
            return Err(Error::Unsupported("exFAT major revision"));
        }
        let ss = byte(b, 108) as u32;
        let cs = byte(b, 109) as u32;
        if !(9..=12).contains(&ss) {
            return Err(Error::BadField("bytes per sector shift"));
        }
        if ss + cs > 25 {
            return Err(Error::BadField("sectors per cluster shift"));
        }
        let nfats = byte(b, 110) as u32;
        if nfats == 0 || nfats > 2 {
            return Err(Error::BadField("number of FATs"));
        }
        let bps = 1u64 << ss;
        let vol = u64le(b, 72);
        if vol == 0 || vol.checked_mul(bps).map_or(true, |x| x > dev_len) {
            return Err(Error::BadField("volume larger than the device"));
        }
        let fat_off_s = u32le(b, 80) as u64;
        let fat_len_s = u32le(b, 84) as u64;
        let heap_s = u32le(b, 88) as u64;
        let count = u32le(b, 92);
        let root = u32le(b, 96);
        if fat_off_s < 24 || fat_len_s == 0 {
            return Err(Error::BadField("FAT position"));
        }
        if count == 0 || count > 0xffff_fff4 {
            return Err(Error::BadField("cluster count"));
        }
        if fat_off_s + nfats as u64 * fat_len_s > heap_s {
            return Err(Error::BadField("FAT overlaps the heap"));
        }
        if heap_s + ((count as u64) << cs) > vol {
            return Err(Error::BadField("heap larger than the volume"));
        }
        if fat_len_s * bps < (count as u64 + 2) * 4 {
            return Err(Error::BadField("FAT too small"));
        }
        if root < 2 || (root as u64) >= count as u64 + 2 {
            return Err(Error::BadField("root cluster"));
        }
        let flags = u16le(b, 106);
        let active = if nfats == 2 { (flags & 1) as u64 } else { 0 };
        Ok(ExfatGeometry {
            bytes_per_sector: bps as u32,
            sector_shift: ss,
            cluster_shift: cs,
            cluster_size: bps << cs,
            num_fats: nfats,
            flags,
            fat_off: (fat_off_s + active * fat_len_s) * bps,
            fat_bytes: fat_len_s * bps,
            heap_off: heap_s * bps,
            cluster_count: count,
            root_cluster: root,
            volume_sectors: vol,
            serial: u32le(b, 100),
            revision,
            percent_in_use: byte(b, 112),
        })
    }
}

/// Verify the boot region checksum (sectors 0-10 against the checksum sector 11).
pub fn verify_boot_checksum<D: BlockDev + ?Sized>(dev: &D, bps: u32) -> Result<()> {
    let mut sec = [0u8; 4096];
    let n = bps as usize;
    let mut cs = 0u32;
    for i in 0..11u64 {
        dev.read_at(i * bps as u64, sec.get_mut(..n).ok_or(Error::Io)?)?;
        for (j, b) in sec.iter().take(n).enumerate() {
            if i == 0 && (j == 106 || j == 107 || j == 112) {
                continue;
            }
            cs = rot_sum32(cs, *b);
        }
    }
    dev.read_at(11 * bps as u64, sec.get_mut(..n).ok_or(Error::Io)?)?;
    for j in 0..n / 4 {
        if u32le(&sec, j * 4) != cs {
            return Err(Error::BadChecksum);
        }
    }
    Ok(())
}

/// Checksum of a directory entry set (all bytes, skipping the checksum field itself).
pub fn set_checksum(set: &[u8]) -> u16 {
    let mut cs = 0u16;
    for (i, b) in set.iter().enumerate() {
        if i == 2 || i == 3 {
            continue;
        }
        cs = (cs << 15 | cs >> 1).wrapping_add(*b as u16);
    }
    cs
}

/// The upcase table: a compressed table from the volume, or the built-in simple folding.
#[derive(Debug, Clone)]
pub struct Upcase {
    table: Vec<u16>,
    pub builtin: bool,
}

impl Upcase {
    pub fn builtin() -> Upcase {
        Upcase { table: Vec::new(), builtin: true }
    }
    pub fn up(&self, c: u16) -> u16 {
        if self.builtin {
            fold(c)
        } else {
            self.table.get(c as usize).copied().unwrap_or(c)
        }
    }
    /// Decode table bytes (little-endian u16 pairs, 0xFFFF n = n identity entries). None if malformed.
    pub fn decode(raw: &[u8]) -> Option<Upcase> {
        if raw.len() % 2 != 0 || raw.is_empty() {
            return None;
        }
        let mut t: Vec<u16> = Vec::new();
        t.try_reserve_exact(65536).ok()?;
        let mut i = 0usize;
        while i < raw.len() / 2 {
            let v = u16le(raw, i * 2);
            if v == 0xffff {
                let n = u16le(raw, i * 2 + 2) as usize;
                i += 2;
                if i > raw.len() / 2 + 1 || t.len() + n > 65536 {
                    return None;
                }
                for _ in 0..n {
                    t.push(t.len() as u16);
                }
            } else {
                if t.len() >= 65536 {
                    return None;
                }
                t.push(v);
                i += 1;
            }
        }
        Some(Upcase { table: t, builtin: false })
    }
    /// Hash stored in the stream extension entry: over the up-cased UTF-16 bytes.
    pub fn name_hash(&self, name: &[u16]) -> u16 {
        let mut h = 0u16;
        for &c in name {
            let u = self.up(c);
            for b in u.to_le_bytes() {
                h = (h << 15 | h >> 1).wrapping_add(b as u16);
            }
        }
        h
    }
    pub fn names_equal(&self, a: &[u16], b: &[u16]) -> bool {
        if self.builtin {
            return names_equal_fold(a, b);
        }
        a.len() == b.len() && a.iter().zip(b.iter()).all(|(x, y)| x == y || self.up(*x) == self.up(*y))
    }
}

pub struct ExfatVolume<D: BlockDev> {
    dev: D,
    g: ExfatGeometry,
    bitmap: Stream,
    upcase: Upcase,
    label: Option<Vec<u16>>,
}

impl<D: BlockDev> ExfatVolume<D> {
    pub fn open(dev: D) -> Result<Self> {
        Self::open_on(dev, 512)
    }
    /// `device_sector` = logical sector size of the device: a smaller file system sector is refused.
    pub fn open_on(dev: D, device_sector: u32) -> Result<Self> {
        let mut b = [0u8; 512];
        if dev.len_bytes() < 512 {
            return Err(Error::Short);
        }
        dev.read_at(0, &mut b)?;
        let g = ExfatGeometry::parse(&b, dev.len_bytes())?;
        if g.bytes_per_sector < device_sector {
            return Err(Error::BadField("sector size below the device's"));
        }
        if dev.len_bytes() < 12 * g.bytes_per_sector as u64 {
            return Err(Error::Short);
        }
        verify_boot_checksum(&dev, g.bytes_per_sector)?;
        let mut v = ExfatVolume {
            dev,
            g,
            bitmap: Stream { storage: Storage::Fixed { off: 0 }, len: 0, valid: 0 },
            upcase: Upcase::builtin(),
            label: None,
        };
        v.scan_root()?;
        Ok(v)
    }
    pub fn geometry(&self) -> &ExfatGeometry {
        &self.g
    }
    pub fn upcase(&self) -> &Upcase {
        &self.upcase
    }
    pub fn label(&self) -> Option<&[u16]> {
        self.label.as_deref()
    }
    pub fn into_dev(self) -> D {
        self.dev
    }

    /// A metadata stream (bitmap, upcase): by its FAT chain, or contiguous when the FAT has nothing for it.
    fn meta_stream(&self, start: u32, len: u64) -> Result<Stream> {
        check_cluster(self, start)?;
        let nfc = self.fat_next(start)? == Fat::Free;
        Ok(Stream { storage: Storage::Chain { start, nfc }, len, valid: len })
    }

    fn scan_root(&mut self) -> Result<()> {
        let mut found_bitmap = false;
        let mut up: Option<(u32, u32, u64)> = None;
        // allocation bitmap entries by their BitmapFlags bit 0 (the second one exists with two FATs)
        let mut bms: [Option<(u32, u64)>; 2] = [None, None];
        let mut label: Option<Vec<u16>> = None;
        {
            let mut s = Slots::new(&*self, self.root());
            while let Some((_, b)) = s.next_slot()? {
                match b[0] {
                    0x00 => break,
                    0x81 if bms[(b[1] & 1) as usize].is_none() => bms[(b[1] & 1) as usize] = Some((u32le(&b, 20), u64le(&b, 24))),
                    0x82 if up.is_none() => up = Some((u32le(&b, 4), u32le(&b, 20), u64le(&b, 24))),
                    0x83 if label.is_none() => {
                        let n = core::cmp::min(b[1] as usize, 11);
                        let l: Vec<u16> = (0..n).map(|i| u16le(&b, 2 + i * 2)).collect();
                        label = Some(l);
                    }
                    _ => {}
                }
            }
        }
        self.label = label;
        // with two FATs the bitmap that matches the active-FAT flag; otherwise the first one found
        let bm = if self.g.num_fats == 2 { bms[(self.g.flags & 1) as usize] } else { bms[0].or(bms[1]) };
        if let Some((start, len)) = bm {
            let need = (self.g.cluster_count as u64).div_ceil(8);
            // longer is fine (the bitmap is padded to a cluster by some formatters); too short is not
            if len < need {
                return Err(Error::BadField("bitmap length"));
            }
            self.bitmap = self.meta_stream(start, len)?;
            found_bitmap = true;
        }
        if !found_bitmap {
            return Err(Error::BadField("no allocation bitmap"));
        }
        if let Some((sum, start, len)) = up {
            if let Some(u) = self.load_upcase(sum, start, len) {
                self.upcase = u;
            }
        }
        Ok(())
    }

    fn load_upcase(&self, sum: u32, start: u32, len: u64) -> Option<Upcase> {
        if len == 0 || len > UPCASE_MAX_BYTES {
            return None;
        }
        let s = self.meta_stream(start, len).ok()?;
        let mut raw = zeroed(len as usize, UPCASE_MAX_BYTES as usize).ok()?;
        let mut got = 0usize;
        while got < raw.len() {
            let n = read_stream(self, &s, got as u64, raw.get_mut(got..)?).ok()?;
            if n == 0 {
                return None;
            }
            got += n;
        }
        let mut cs = 0u32;
        for b in &raw {
            cs = rot_sum32(cs, *b);
        }
        if cs != sum {
            return None;
        }
        Upcase::decode(&raw)
    }

    pub fn root(&self) -> Stream {
        Stream {
            storage: Storage::Chain { start: self.g.root_cluster, nfc: false },
            len: u64::MAX,
            valid: u64::MAX,
        }
    }
    pub fn dir_stream(&self, e: &DirEntry) -> Result<Stream> {
        if !e.is_dir {
            return Err(Error::BadField("not a directory"));
        }
        if e.size > EXFAT_DIR_CAP {
            return Err(Error::TooLarge);
        }
        if e.size == 0 {
            return Ok(Stream { storage: Storage::Fixed { off: 0 }, len: 0, valid: 0 });
        }
        check_cluster(self, e.first_cluster)?;
        Ok(Stream {
            storage: Storage::Chain { start: e.first_cluster, nfc: e.no_fat_chain },
            len: e.size,
            valid: e.size,
        })
    }
    pub fn file_stream(&self, e: &DirEntry) -> Stream {
        Stream {
            storage: Storage::Chain { start: e.first_cluster, nfc: e.no_fat_chain },
            len: e.size,
            valid: core::cmp::min(e.valid_len, e.size),
        }
    }
    pub fn read(&self, s: &Stream, off: u64, buf: &mut [u8]) -> Result<usize> {
        read_stream(self, s, off, buf)
    }
    /// Like `read`, with a position hint that makes sequential reads O(1) per call.
    pub fn read_hint(&self, s: &Stream, off: u64, buf: &mut [u8], hint: &mut Hint) -> Result<usize> {
        read_stream_hint(self, s, off, buf, hint)
    }
    pub fn read_dir<'a>(&'a self, dir: &Stream) -> ExfatDirIter<'a, D> {
        ExfatDirIter { slots: Slots::new(self, *dir), pending: None, idx: 0, fused: false, skipped: 0 }
    }
    /// The directory whose clusters are `ext` (see `Slots::over`).
    pub fn read_dir_over<'a>(&'a self, ext: &'a ExtMap) -> ExfatDirIter<'a, D> {
        ExfatDirIter { slots: Slots::over(self, ext), pending: None, idx: 0, fused: false, skipped: 0 }
    }
    /// The allocation bitmap.
    pub fn bitmap(&self) -> &Stream {
        &self.bitmap
    }
    pub fn lookup(&self, dir: &Stream, name: &[u16]) -> Result<Option<DirEntry>> {
        for e in self.read_dir(dir) {
            let e = e?;
            if self.upcase.names_equal(&e.name, name) {
                return Ok(Some(e));
            }
        }
        Ok(None)
    }
    /// Is cluster `c` marked in the allocation bitmap?
    pub fn is_allocated(&self, c: u32) -> Result<bool> {
        check_cluster(self, c)?;
        let i = c as u64 - 2;
        let mut b = [0u8; 1];
        if read_stream(self, &self.bitmap, i / 8, &mut b)? != 1 {
            return Err(Error::ChainShort);
        }
        Ok(b[0] >> (i % 8) & 1 != 0)
    }
    /// Number of allocated clusters according to the bitmap. Reads as much of it as the volume has clusters, whatever its length says.
    pub fn count_allocated(&self) -> Result<u64> {
        let total = self.g.cluster_count as u64;
        let mut buf = [0u8; 4096];
        let mut off = 0u64;
        let mut n = 0u64;
        let len = self.bitmap.len.min(total.div_ceil(8));
        let mut hint = Hint::default();
        while off < len {
            let want = (len - off).min(buf.len() as u64) as usize;
            let part = buf.get_mut(..want).ok_or(Error::OutOfRange)?;
            let got = read_stream_hint(self, &self.bitmap, off, part, &mut hint)?;
            if got == 0 {
                return Err(Error::ChainShort);
            }
            for (k, b) in buf.iter().take(got).enumerate() {
                let base = (off + k as u64) * 8;
                let mut v = *b;
                if base + 8 > total {
                    let keep = total.saturating_sub(base) as u32;
                    v &= if keep >= 8 { 0xff } else { ((1u16 << keep) - 1) as u8 };
                }
                n += v.count_ones() as u64;
            }
            off += got as u64;
        }
        Ok(n)
    }
}

impl<D: BlockDev> Volume for ExfatVolume<D> {
    type Dev = D;
    fn dev(&self) -> &D {
        &self.dev
    }
    fn cluster_count(&self) -> u32 {
        self.g.cluster_count
    }
    fn cluster_size(&self) -> u64 {
        self.g.cluster_size
    }
    fn cluster_off(&self, c: u32) -> Result<u64> {
        check_cluster(self, c)?;
        Ok(self.g.heap_off + (c as u64 - 2) * self.g.cluster_size)
    }
    fn dir_cap(&self) -> u64 {
        EXFAT_DIR_CAP
    }
    fn fat_next(&self, c: u32) -> Result<Fat> {
        if (c as u64) >= self.g.cluster_count as u64 + 2 {
            return Err(Error::BadCluster(c));
        }
        let off = c as u64 * 4;
        if off + 4 > self.g.fat_bytes {
            return Err(Error::BadCluster(c));
        }
        let mut b = [0u8; 4];
        self.dev.read_at(self.g.fat_off + off, &mut b)?;
        let v = u32::from_le_bytes(b);
        Ok(match v {
            0 => Fat::Free,
            0xffff_fff7 => Fat::Bad,
            0xffff_fff8..=0xffff_ffff => Fat::End,
            n => Fat::Next(n),
        })
    }
}

pub struct ExfatDirIter<'a, D: BlockDev> {
    slots: Slots<'a, ExfatVolume<D>>,
    pending: Option<(u64, [u8; 32], u32)>,
    /// Index of the slot `pull` returned last.
    idx: u32,
    fused: bool,
    /// Entry sets that were skipped as damaged.
    pub skipped: u32,
}

impl<'a, D: BlockDev> ExfatDirIter<'a, D> {
    fn pull(&mut self) -> Result<Option<(u64, [u8; 32])>> {
        match self.pending.take() {
            Some((q, s, i)) => {
                self.idx = i;
                Ok(Some((q, s)))
            }
            None => {
                let r = self.slots.next_slot();
                self.idx = self.slots.index();
                r
            }
        }
    }

    fn step(&mut self) -> Result<Option<DirEntry>> {
        loop {
            let (pos, p) = match self.pull()? {
                Some(x) => x,
                None => return Ok(None),
            };
            if p[0] == 0 {
                return Ok(None);
            }
            if p[0] != 0x85 {
                continue; // bitmap, upcase, label, deleted, stray secondary, anything else
            }
            let slot = self.idx;
            let sc = p[1] as usize;
            if !(2..=18).contains(&sc) {
                self.skipped += 1;
                continue;
            }
            let mut set = [0u8; 19 * 32];
            set[..32].copy_from_slice(&p);
            let mut got = 0usize;
            let mut aborted = false;
            while got < sc {
                match self.pull()? {
                    None => {
                        aborted = true;
                        break;
                    }
                    Some((q, s)) => {
                        let t = s[0];
                        if t == 0 || t & 0xc0 == 0x80 {
                            // end marker or the next primary entry: the set is cut short
                            self.pending = Some((q, s, self.idx));
                            aborted = true;
                            break;
                        }
                        if t & 0x80 == 0 {
                            aborted = true;
                            break;
                        }
                        set[(got + 1) * 32..(got + 2) * 32].copy_from_slice(&s);
                        got += 1;
                    }
                }
            }
            if aborted {
                self.skipped += 1;
                continue;
            }
            match self.make_entry(pos, slot, &set[..(sc + 1) * 32], sc) {
                Some(e) => return Ok(Some(e)),
                None => self.skipped += 1,
            }
        }
    }

    fn make_entry(&self, pos: u64, slot: u32, set: &[u8], sc: usize) -> Option<DirEntry> {
        if set_checksum(set) != u16le(set, 2) {
            return None;
        }
        let st = set.get(32..64)?;
        if st[0] != 0xc0 {
            return None;
        }
        let nl = st[3] as usize;
        let nn = nl.div_ceil(15);
        if nl == 0 || nn + 1 > sc {
            return None;
        }
        let mut name: Vec<u16> = Vec::new();
        name.try_reserve_exact(nl).ok()?;
        for i in 0..nn {
            let n = set.get((2 + i) * 32..(3 + i) * 32)?;
            if n[0] != 0xc1 {
                return None;
            }
            for k in 0..15 {
                if name.len() < nl {
                    name.push(u16le(n, 2 + k * 2));
                }
            }
        }
        let attr = u16le(set, 4);
        let flags = st[1];
        let valid = u64le(st, 8);
        let first = u32le(st, 20);
        let size = u64le(st, 24);
        let nfc = flags & 2 != 0;
        if valid > size {
            return None;
        }
        let v = self.slots_volume();
        if size > 0 || first != 0 {
            if first < 2 || (first as u64) >= v.1 as u64 + 2 {
                return None;
            }
            if nfc {
                let n = size.div_ceil(v.0);
                if (first as u64).checked_add(n)? > v.1 as u64 + 2 {
                    return None;
                }
            }
        }
        Some(DirEntry {
            name,
            short: None,
            long: true,
            attr,
            is_dir: attr & ATTR_DIR != 0,
            size,
            valid_len: valid,
            first_cluster: first,
            no_fat_chain: nfc,
            ctime: exfat_time(u32le(set, 8), set[20], set[22]),
            mtime: exfat_time(u32le(set, 12), set[21], set[23]),
            atime: exfat_time(u32le(set, 16), 0, set[24]),
            pos,
            first_pos: pos,
            slots: sc as u32 + 1,
            slot,
        })
    }

    /// (cluster size, cluster count) of the volume.
    fn slots_volume(&self) -> (u64, u32) {
        self.slots.volume_dims()
    }
}

impl<'a, D: BlockDev> Iterator for ExfatDirIter<'a, D> {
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
