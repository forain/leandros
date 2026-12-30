//! Read-only look at an NTFS volume, enough to answer one question before a
//! dual-boot install touches the disk: has Windows really shut down and is the
//! volume consistent? Nothing here writes. Every size and count from the disk is
//! bounded before it is used, and whatever cannot be read is an error, which the
//! caller treats as "do not install".

use std::io::{Read, Seek, SeekFrom};

const MAX_RECORD: u64 = 64 << 10;
const MAX_RUNS: usize = 4096;
const MAX_INDEX_BLOCKS: usize = 4096;
const MFT_VOLUME: u64 = 3;
const MFT_ROOT: u64 = 5;
const MFT_BITMAP: u64 = 6;
/// Largest cluster bitmap that is read (64 TiB with clusters of 4 KiB).
const MAX_BITMAP: u64 = 2 << 30;
const AT_ATTRIBUTE_LIST: u32 = 0x20;
const AT_VOLUME_NAME: u32 = 0x60;
const AT_VOLUME_INFORMATION: u32 = 0x70;
const AT_DATA: u32 = 0x80;
const AT_INDEX_ROOT: u32 = 0x90;
const AT_INDEX_ALLOCATION: u32 = 0xA0;
const AT_END: u32 = 0xFFFF_FFFF;
const VOLUME_IS_DIRTY: u16 = 0x0001;
const VOLUME_CHKDSK_UNDERWAY: u16 = 0x4000;

/// What the first sector says about a partition.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Ntfs,
    BitLocker,
    Other,
}

pub fn kind(boot: &[u8]) -> Kind {
    match boot.get(3..11) {
        Some(b"NTFS    ") => Kind::Ntfs,
        Some(b"-FVE-FS-") => Kind::BitLocker,
        _ => Kind::Other,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Hibernation {
    /// No `hiberfil.sys`, or one whose image was used up or never written.
    No,
    /// The file holds the image of a suspended (or "fast startup") Windows.
    Yes,
    /// Under 4 KiB: a volume of a hibernated Windows that lives elsewhere.
    OtherVolume,
}

#[derive(Clone, Debug)]
pub struct State {
    /// The volume's name, empty when it has none.
    pub label: String,
    pub dirty: bool,
    pub hibernation: Hibernation,
    /// A Windows is installed on the volume: the root directory has the two directories its setup makes.
    pub windows: bool,
}

fn u16_at(b: &[u8], o: usize) -> Result<u16, String> {
    let s = o.checked_add(2).and_then(|e| b.get(o..e)).ok_or("NTFS structure cut off")?;
    Ok(u16::from_le_bytes([s[0], s[1]]))
}
fn u32_at(b: &[u8], o: usize) -> Result<u32, String> {
    let s = o.checked_add(4).and_then(|e| b.get(o..e)).ok_or("NTFS structure cut off")?;
    Ok(u32::from_le_bytes(s.try_into().unwrap()))
}
fn u64_at(b: &[u8], o: usize) -> Result<u64, String> {
    let s = o.checked_add(8).and_then(|e| b.get(o..e)).ok_or("NTFS structure cut off")?;
    Ok(u64::from_le_bytes(s.try_into().unwrap()))
}

/// Extent of an attribute: (first cluster in the file, clusters, disk cluster or a hole).
type Run = (u64, u64, Option<u64>);

struct Attr<'a> {
    kind: u32,
    name: Vec<u16>,
    body: &'a [u8],
}

impl Attr<'_> {
    fn non_resident(&self) -> bool {
        self.body[8] != 0
    }
    fn value(&self) -> Result<&[u8], String> {
        let (len, ofs) = (u32_at(self.body, 0x10)? as usize, u16_at(self.body, 0x14)? as usize);
        ofs.checked_add(len).and_then(|e| self.body.get(ofs..e)).ok_or_else(|| "resident value outside its attribute".into())
    }
    fn data_size(&self) -> Result<u64, String> {
        if self.non_resident() { u64_at(self.body, 0x30) } else { Ok(u32_at(self.body, 0x10)? as u64) }
    }
}

struct Vol<'a, F: Read + Seek> {
    f: &'a mut F,
    base: u64,
    bytes: u64,
    cluster: u64,
    record: u64,
    index_block: u64,
    mft: Vec<Run>,
}

/// Undo the per-sector update sequence of a FILE or INDX block; a mismatch is a torn write.
fn fixup(b: &mut [u8]) -> Result<(), String> {
    let (ofs, n) = (u16_at(b, 4)? as usize, u16_at(b, 6)? as usize);
    if n != b.len() / 512 + 1 || ofs + n * 2 > 510 {
        return Err("bad NTFS update sequence".into());
    }
    let usn = u16_at(b, ofs)?;
    for i in 1..n {
        let end = i * 512 - 2;
        if u16_at(b, end)? != usn {
            return Err("NTFS block is torn (update sequence mismatch)".into());
        }
        let v = u16_at(b, ofs + i * 2)?;
        b[end..end + 2].copy_from_slice(&v.to_le_bytes());
    }
    Ok(())
}

/// Attributes of a fixed-up MFT record that is in use.
fn attrs(rec: &[u8]) -> Result<Vec<Attr<'_>>, String> {
    if u16_at(rec, 0x16)? & 1 == 0 {
        return Err("NTFS file record is not in use".into());
    }
    let mut o = u16_at(rec, 0x14)? as usize;
    let mut v = Vec::new();
    loop {
        let kind = u32_at(rec, o)?;
        if kind == AT_END {
            return Ok(v);
        }
        let len = u32_at(rec, o + 4)? as usize;
        if len < 0x18 || len % 8 != 0 {
            return Err("bad NTFS attribute length".into());
        }
        let body = o.checked_add(len).and_then(|e| rec.get(o..e)).ok_or("NTFS attribute outside its record")?;
        let (nlen, nofs) = (body[9] as usize, u16_at(body, 0xA)? as usize);
        let name = (0..nlen).map(|i| u16_at(body, nofs + i * 2)).collect::<Result<Vec<_>, _>>()?;
        if body[8] != 0 && len < 0x40 {
            return Err("bad NTFS non-resident attribute".into());
        }
        v.push(Attr { kind, name, body });
        o += len;
    }
}

/// Decode the mapping pairs of a non-resident attribute that starts at cluster 0 of the file.
fn runs(a: &Attr) -> Result<Vec<Run>, String> {
    if u64_at(a.body, 0x10)? != 0 {
        return Err("NTFS attribute continues in another record".into());
    }
    let mut p = u16_at(a.body, 0x20)? as usize;
    let (mut vcn, mut lcn) = (0u64, 0i64);
    let mut out = Vec::new();
    loop {
        let h = *a.body.get(p).ok_or("NTFS run list cut off")?;
        if h == 0 {
            return Ok(out);
        }
        let (nl, no) = ((h & 15) as usize, (h >> 4) as usize);
        let raw = a.body.get(p + 1..p + 1 + nl + no).ok_or("NTFS run list cut off")?;
        if nl == 0 || nl > 8 || no > 8 || out.len() >= MAX_RUNS {
            return Err("bad NTFS run list".into());
        }
        let len = raw[..nl].iter().rev().fold(0u64, |v, &b| v << 8 | b as u64);
        let target = if no == 0 {
            None
        } else {
            let top = raw[nl + no - 1] as i8 as i64;
            let d = raw[nl..nl + no - 1].iter().rev().fold(top, |v, &b| v << 8 | b as i64);
            lcn = lcn.checked_add(d).filter(|&l| l >= 0).ok_or("bad NTFS run list")?;
            Some(lcn as u64)
        };
        out.push((vcn, len, target));
        vcn = vcn.checked_add(len).ok_or("bad NTFS run list")?;
        p += 1 + nl + no;
    }
}

/// Size field of the boot sector: positive = clusters, negative = 2^-n bytes.
fn unit(v: u8, cluster: u64) -> Result<u64, String> {
    let n = v as i8;
    let b = if n > 0 { cluster.saturating_mul(n as u64) } else { 1u64.checked_shl(-(n as i32) as u32).unwrap_or(0) };
    if !(512..=MAX_RECORD).contains(&b) || !b.is_power_of_two() {
        return Err(format!("unsupported NTFS record size {b}"));
    }
    Ok(b)
}

impl<'a, F: Read + Seek> Vol<'a, F> {
    /// Volume in `f` at byte `base`, `len` bytes long (the partition).
    fn open(f: &'a mut F, base: u64, len: u64) -> Result<Self, String> {
        let mut bs = [0u8; 512];
        f.seek(SeekFrom::Start(base)).and_then(|_| f.read_exact(&mut bs)).map_err(|e| e.to_string())?;
        if kind(&bs) != Kind::Ntfs {
            return Err("not an NTFS volume".into());
        }
        let ss = u16_at(&bs, 0x0B)? as u64;
        let spc = match bs[0x0D] {
            v @ 1..=0x80 => v as u64,
            v => 1u64.checked_shl(256 - v as u32).unwrap_or(0), // 0xF4.. = 2^(256 - v) sectors
        };
        let cluster = ss.checked_mul(spc).unwrap_or(0);
        if !(512..=4096).contains(&ss) || !ss.is_power_of_two() || !cluster.is_power_of_two() || cluster > 2 << 20 {
            return Err("unsupported NTFS geometry".into());
        }
        let bytes = u64_at(&bs, 0x28)?.checked_mul(ss).filter(|&b| b <= len).ok_or("the NTFS volume is larger than its partition")?;
        let mut v = Vol { f, base, bytes, cluster, record: unit(bs[0x40], cluster)?, index_block: unit(bs[0x44], cluster)?, mft: Vec::new() };
        // Record 0 describes the MFT itself.
        let at = u64_at(&bs, 0x30)?.checked_mul(cluster).ok_or("bad NTFS MFT position")?;
        let mut rec = v.read(at, v.record)?;
        v.check_block(&mut rec, b"FILE")?;
        let list = attrs(&rec)?;
        let data = list.iter().find(|a| a.kind == AT_DATA && a.name.is_empty()).ok_or("the NTFS MFT has no data")?;
        if !data.non_resident() {
            return Err("the NTFS MFT has no extents".into());
        }
        v.mft = runs(data)?;
        Ok(v)
    }

    fn read(&mut self, at: u64, len: u64) -> Result<Vec<u8>, String> {
        if at.checked_add(len).map_or(true, |e| e > self.bytes) {
            return Err("NTFS extent outside the volume".into());
        }
        let mut b = vec![0u8; len as usize];
        self.f.seek(SeekFrom::Start(self.base + at)).and_then(|_| self.f.read_exact(&mut b)).map_err(|e| e.to_string())?;
        Ok(b)
    }

    fn check_block(&self, b: &mut [u8], magic: &[u8; 4]) -> Result<(), String> {
        if b.get(..4) != Some(&magic[..]) {
            return Err(format!("NTFS {} block has a wrong signature", String::from_utf8_lossy(magic)));
        }
        fixup(b)
    }

    /// `len` bytes (at most 64 KiB) at byte `off` of a mapped attribute.
    fn read_runs(&mut self, runs: &[Run], mut off: u64, len: u64) -> Result<Vec<u8>, String> {
        let mut out = Vec::new();
        while (out.len() as u64) < len {
            let vcn = off / self.cluster;
            let &(first, n, lcn) = runs.iter().find(|r| vcn >= r.0 && vcn - r.0 < r.1).ok_or("NTFS block is not mapped")?;
            let skip = off - first * self.cluster;
            let avail = n.checked_mul(self.cluster).ok_or("bad NTFS run list")? - skip;
            let k = avail.min(len - out.len() as u64);
            match lcn {
                Some(l) => {
                    let at = l.checked_mul(self.cluster).and_then(|a| a.checked_add(skip)).ok_or("bad NTFS run list")?;
                    out.extend(self.read(at, k)?);
                }
                None => out.resize(out.len() + k as usize, 0),
            }
            off += k;
        }
        Ok(out)
    }

    fn mft_record(&mut self, n: u64) -> Result<Vec<u8>, String> {
        let runs = std::mem::take(&mut self.mft);
        let r = n.checked_mul(self.record).ok_or_else(|| "bad NTFS file number".to_string()).and_then(|o| self.read_runs(&runs, o, self.record));
        self.mft = runs;
        let mut b = r?;
        self.check_block(&mut b, b"FILE")?;
        Ok(b)
    }

    fn dirty(&mut self) -> Result<bool, String> {
        let rec = self.mft_record(MFT_VOLUME)?;
        let list = attrs(&rec)?;
        let a = list.iter().find(|a| a.kind == AT_VOLUME_INFORMATION && !a.non_resident()).ok_or("the NTFS volume has no state")?;
        Ok(u16_at(a.value()?, 10)? & (VOLUME_IS_DIRTY | VOLUME_CHKDSK_UNDERWAY) != 0)
    }

    fn label(&mut self) -> Result<String, String> {
        let rec = self.mft_record(MFT_VOLUME)?;
        let list = attrs(&rec)?;
        let Some(a) = list.iter().find(|a| a.kind == AT_VOLUME_NAME && !a.non_resident()) else { return Ok(String::new()) };
        let units: Vec<u16> = a.value()?.chunks_exact(2).take(128).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
        Ok(String::from_utf16_lossy(&units).chars().filter(|c| !c.is_control() && *c != '"').collect())
    }

    /// File number of `name` in the root directory. Walks the whole index tree, so the volume's
    /// own collation table is not needed.
    fn find_in_root(&mut self, name: &str) -> Result<Option<u64>, String> {
        let i30: Vec<u16> = "$I30".encode_utf16().collect();
        let rec = self.mft_record(MFT_ROOT)?;
        let list = attrs(&rec)?;
        if list.iter().any(|a| a.kind == AT_ATTRIBUTE_LIST) {
            return Err("the NTFS root directory is spread over several records".into());
        }
        let root = list.iter().find(|a| a.kind == AT_INDEX_ROOT && a.name == i30 && !a.non_resident()).ok_or("the NTFS root directory has no index")?;
        let map = match list.iter().find(|a| a.kind == AT_INDEX_ALLOCATION && a.name == i30) {
            Some(a) if a.non_resident() => runs(a)?,
            Some(_) => return Err("bad NTFS directory index".into()),
            None => Vec::new(),
        };
        // Sub-node numbers count clusters, or sectors when a block is smaller than a cluster.
        let step = if self.index_block >= self.cluster { self.cluster } else { 512 };
        let mut todo = Vec::new();
        if let Some(n) = scan_node(root.value()?, 0x10, name, &mut todo)? {
            return Ok(Some(n));
        }
        let mut seen = std::collections::HashSet::new();
        while let Some(vcn) = todo.pop() {
            if !seen.insert(vcn) || seen.len() > MAX_INDEX_BLOCKS {
                return Err("the NTFS directory index has a loop or is too large".into());
            }
            let off = vcn.checked_mul(step).ok_or("bad NTFS directory index")?;
            let mut b = self.read_runs(&map, off, self.index_block)?;
            self.check_block(&mut b, b"INDX")?;
            if let Some(n) = scan_node(&b, 0x18, name, &mut todo)? {
                return Ok(Some(n));
            }
        }
        Ok(None)
    }

    /// Bytes of the clusters that no file has.
    fn free(&mut self) -> Result<u64, String> {
        let rec = self.mft_record(MFT_BITMAP)?;
        let list = attrs(&rec)?;
        let a = list.iter().find(|a| a.kind == AT_DATA && a.name.is_empty()).ok_or("the NTFS volume has no cluster bitmap")?;
        let clusters = self.bytes / self.cluster;
        let len = clusters.div_ceil(8);
        if a.data_size()? < len || len > MAX_BITMAP {
            return Err("bad size of the NTFS cluster bitmap".into());
        }
        let map = if a.non_resident() { runs(a)? } else { Vec::new() };
        let (mut free, mut off) = (0u64, 0u64);
        while off < len {
            let n = (len - off).min(MAX_RECORD);
            let mut b = if a.non_resident() { self.read_runs(&map, off, n)? } else { a.value()?.get(off as usize..(off + n) as usize).ok_or("NTFS bitmap cut off")?.to_vec() };
            off += n;
            if off == len && clusters % 8 != 0 {
                // Bits after the last cluster are not space.
                *b.last_mut().unwrap() |= 0xFFu8 << (clusters % 8);
            }
            free += b.iter().map(|v| v.count_zeros() as u64).sum::<u64>();
        }
        Ok(free * self.cluster)
    }

    fn hibernation(&mut self) -> Result<Hibernation, String> {
        let Some(n) = self.find_in_root("hiberfil.sys")? else { return Ok(Hibernation::No) };
        let rec = self.mft_record(n)?;
        let list = attrs(&rec)?;
        let a = list.iter().find(|a| a.kind == AT_DATA && a.name.is_empty()).ok_or("hiberfil.sys cannot be read")?;
        if a.data_size()? < 4096 {
            return Ok(Hibernation::OtherVolume);
        }
        if !a.non_resident() {
            return Err("hiberfil.sys cannot be read".into());
        }
        let map = runs(a)?;
        // Clusters past the initialized size read as zeros, whatever the disk holds.
        let init = u64_at(a.body, 0x38)?.min(4096) as usize;
        let mut h = self.read_runs(&map, 0, 4096)?;
        h[init..].fill(0);
        let resumed = h[..4].eq_ignore_ascii_case(b"wake");
        Ok(if resumed || h.iter().all(|&b| b == 0) { Hibernation::No } else { Hibernation::Yes })
    }
}

/// Entries of one index node whose header is at `hdr`: the file number of `name`, sub-nodes go to `todo`.
fn scan_node(b: &[u8], hdr: usize, name: &str, todo: &mut Vec<u64>) -> Result<Option<u64>, String> {
    let end = hdr.checked_add(u32_at(b, hdr + 4)? as usize).filter(|&e| e <= b.len()).ok_or("bad NTFS index node")?;
    let b = &b[..end];
    let mut o = hdr.checked_add(u32_at(b, hdr)? as usize).ok_or("bad NTFS index node")?;
    loop {
        let (len, klen, flags) = (u16_at(b, o + 8)? as usize, u16_at(b, o + 10)? as usize, u16_at(b, o + 12)?);
        if len < 0x10 || len % 8 != 0 || o + len > b.len() || klen > len - 0x10 {
            return Err("bad NTFS index entry".into());
        }
        if flags & 1 != 0 {
            if len < 0x18 {
                return Err("bad NTFS index entry".into());
            }
            todo.push(u64_at(b, o + len - 8)?);
        }
        if flags & 2 != 0 {
            return Ok(None);
        }
        let key = &b[o + 0x10..o + 0x10 + klen];
        let n = *key.get(0x40).ok_or("bad NTFS index entry")? as usize;
        let units = (0..n).map(|i| u16_at(key, 0x42 + i * 2)).collect::<Result<Vec<_>, _>>()?;
        if String::from_utf16_lossy(&units).eq_ignore_ascii_case(name) {
            return Ok(Some(u64_at(b, o)? & 0xFFFF_FFFF_FFFF));
        }
        o += len;
    }
}

/// State of the NTFS volume at byte `base` of `f`, `len` bytes long.
pub fn state<F: Read + Seek>(f: &mut F, base: u64, len: u64) -> Result<State, String> {
    let mut v = Vol::open(f, base, len)?;
    let windows = v.find_in_root("Windows")?.is_some() && v.find_in_root("Program Files")?.is_some();
    let label = v.label().unwrap_or_default(); // only for the person to read
    Ok(State { label, dirty: v.dirty()?, hibernation: v.hibernation()?, windows })
}

/// Free bytes of the NTFS volume at byte `base` of `f`, `len` bytes long.
pub fn free<F: Read + Seek>(f: &mut F, base: u64, len: u64) -> Result<u64, String> {
    Vol::open(f, base, len)?.free()
}

#[cfg(test)]
pub(crate) mod testimg {
    //! A minimal NTFS volume: 4 KiB clusters, 1 KiB records, the MFT in two extents.
    pub const LEN: u64 = 1 << 20;
    const CL: usize = 4096;

    #[derive(Clone, Default)]
    pub struct Spec {
        pub vol_flags: u16,
        /// First bytes of hiberfil.sys (4 KiB or shorter = its whole size); None = no such file.
        pub hiber: Option<Vec<u8>>,
        /// Put the entry into a sub-node of the directory index.
        pub subnode: bool,
        /// The sub-node points to itself.
        pub looped: bool,
        pub initialized: Option<u64>,
        /// A volume without an installed Windows.
        pub data: bool,
        /// $Bitmap in a cluster of its own.
        pub bitmap_on_disk: bool,
    }

    fn seal(b: &mut [u8], usa: usize) {
        let n = b.len() / 512 + 1;
        b[4..6].copy_from_slice(&(usa as u16).to_le_bytes());
        b[6..8].copy_from_slice(&(n as u16).to_le_bytes());
        b[usa..usa + 2].copy_from_slice(&[7, 0]);
        for i in 1..n {
            let e = i * 512 - 2;
            let old = [b[e], b[e + 1]];
            b[usa + i * 2..usa + i * 2 + 2].copy_from_slice(&old);
            b[e..e + 2].copy_from_slice(&[7, 0]);
        }
    }

    fn attr(kind: u32, name: &str, resident: Option<&[u8]>, nonres: Option<(&[u8], u64, u64)>) -> Vec<u8> {
        let n: Vec<u8> = name.encode_utf16().flat_map(|c| c.to_le_bytes()).collect();
        let head = if resident.is_some() { 0x18 } else { 0x40 };
        let mut a = vec![0u8; head];
        a[0..4].copy_from_slice(&kind.to_le_bytes());
        a[9] = (n.len() / 2) as u8;
        a[0xA..0xC].copy_from_slice(&(head as u16).to_le_bytes());
        a.extend(&n);
        a.resize(a.len().next_multiple_of(8), 0);
        let vo = a.len() as u16;
        if let Some(v) = resident {
            a[0x10..0x14].copy_from_slice(&(v.len() as u32).to_le_bytes());
            a[0x14..0x16].copy_from_slice(&vo.to_le_bytes());
            a.extend(v);
        }
        if let Some((r, size, init)) = nonres {
            a[8] = 1;
            a[0x20..0x22].copy_from_slice(&vo.to_le_bytes());
            a[0x28..0x30].copy_from_slice(&size.next_multiple_of(CL as u64).to_le_bytes());
            a[0x30..0x38].copy_from_slice(&size.to_le_bytes());
            a[0x38..0x40].copy_from_slice(&init.to_le_bytes());
            a.extend(r);
        }
        a.resize(a.len().next_multiple_of(8), 0);
        let l = a.len() as u32;
        a[4..8].copy_from_slice(&l.to_le_bytes());
        a
    }

    fn record(list: &[Vec<u8>]) -> Vec<u8> {
        let mut r = vec![0u8; 1024];
        r[..4].copy_from_slice(b"FILE");
        r[0x14] = 0x38;
        r[0x16] = 1;
        let mut o = 0x38;
        for a in list {
            r[o..o + a.len()].copy_from_slice(a);
            o += a.len();
        }
        r[o..o + 4].copy_from_slice(&[0xFF; 4]);
        seal(&mut r, 0x30);
        r
    }

    fn entry(file: u64, name: &str, child: Option<u64>) -> Vec<u8> {
        let mut k = Vec::new();
        if !name.is_empty() {
            k = vec![0u8; 0x42];
            k[0x40] = name.len() as u8;
            k.extend(name.encode_utf16().flat_map(|c| c.to_le_bytes()));
        }
        let mut e = vec![0u8; 0x10];
        e[..8].copy_from_slice(&(file | 1 << 48).to_le_bytes());
        e[10..12].copy_from_slice(&(k.len() as u16).to_le_bytes());
        e[12] = child.is_some() as u8 | if name.is_empty() { 2 } else { 0 };
        e.extend(&k);
        e.resize(e.len().next_multiple_of(8), 0);
        if let Some(c) = child {
            e.extend(c.to_le_bytes());
        }
        let l = e.len() as u16;
        e[8..10].copy_from_slice(&l.to_le_bytes());
        e
    }

    fn node(entries: &[Vec<u8>], first: u32) -> Vec<u8> {
        let body: Vec<u8> = entries.concat();
        let mut h = vec![0u8; 16];
        h[..4].copy_from_slice(&first.to_le_bytes());
        h[4..8].copy_from_slice(&(first + body.len() as u32).to_le_bytes());
        h.resize(first as usize, 0);
        h.extend(body);
        h
    }

    pub fn build(s: &Spec) -> Vec<u8> {
        let mut d = vec![0u8; LEN as usize];
        d[3..11].copy_from_slice(b"NTFS    ");
        d[0x0B..0x0D].copy_from_slice(&512u16.to_le_bytes());
        d[0x0D] = 8;
        d[0x28..0x30].copy_from_slice(&(LEN / 512 - 1).to_le_bytes());
        d[0x30..0x38].copy_from_slice(&40u64.to_le_bytes());
        d[0x40] = 0xF6; // 1024
        d[0x44] = 1; // 4096
        // MFT: records 0..4 at cluster 40, 4..8 at cluster 30 (a negative delta).
        let mut put = |n: usize, r: Vec<u8>| {
            let at = if n < 4 { 40 * CL + n * 1024 } else { 30 * CL + (n - 4) * 1024 };
            d[at..at + 1024].copy_from_slice(&r);
        };
        put(0, record(&[attr(0x80, "", None, Some((&[0x11, 1, 40, 0x11, 1, 0xF6, 0], 8192, 8192)))]));
        let mut vi = [0u8; 12];
        vi[8] = 3;
        vi[9] = 1;
        vi[10..12].copy_from_slice(&s.vol_flags.to_le_bytes());
        let name: Vec<u8> = "Disk C".encode_utf16().flat_map(|c| c.to_le_bytes()).collect();
        put(3, record(&[attr(0x60, "", Some(&name), None), attr(0x70, "", Some(&vi), None)]));
        let hib = |c| entry(7, "hiberfil.sys", c);
        let mut top = vec![entry(4, "Windows", None)];
        if !s.data {
            top.insert(0, entry(7, "Program Files", None));
        }
        if s.hiber.is_some() && !s.subnode {
            top.push(hib(None));
        }
        top.push(entry(0, "", s.subnode.then_some(0)));
        let mut ir = vec![0u8; 16];
        ir[0] = 0x30;
        ir[8..12].copy_from_slice(&4096u32.to_le_bytes());
        ir.extend(node(&top, 16));
        let mut dir = vec![attr(0x90, "$I30", Some(&ir), None)];
        if s.subnode {
            dir.push(attr(0xA0, "$I30", None, Some((&[0x11, 1, 50, 0], 4096, 4096))));
        }
        put(5, record(&dir));
        if let Some(h) = &s.hiber {
            let a = if h.len() < 512 {
                attr(0x80, "", Some(h), None)
            } else {
                attr(0x80, "", None, Some((&[0x11, 4, 60, 0], 16384, s.initialized.unwrap_or(16384))))
            };
            put(7, record(&[a]));
        }
        // 255 clusters (the last one has the copy of the boot sector), 100 of them in use. Bit 255 is clear, but it is not space.
        let mut bm = vec![0u8; 32];
        bm[..12].fill(0xFF);
        bm[12] = 0x0F;
        put(6, record(&[if s.bitmap_on_disk { attr(0x80, "", None, Some((&[0x11, 1, 70, 0], 32, 32))) } else { attr(0x80, "", Some(&bm), None) }]));
        if let Some(h) = s.hiber.as_ref().filter(|h| h.len() >= 512) {
            d[60 * CL..60 * CL + h.len()].copy_from_slice(h);
        }
        if s.bitmap_on_disk {
            d[70 * CL..70 * CL + 32].copy_from_slice(&bm);
        }
        if s.subnode {
            let mut b = vec![0u8; CL];
            b[..4].copy_from_slice(b"INDX");
            let mut l = vec![entry(4, "a", None)];
            if s.hiber.is_some() {
                l.push(hib(None));
            }
            l.push(entry(0, "", s.looped.then_some(0)));
            let n = node(&l, 0x28);
            b[0x18..0x18 + n.len()].copy_from_slice(&n);
            seal(&mut b, 0x28);
            d[50 * CL..51 * CL].copy_from_slice(&b);
        }
        d
    }

    pub fn header(sig: &[u8]) -> Option<Vec<u8>> {
        let mut h = vec![0u8; 4096];
        h[..sig.len()].copy_from_slice(sig);
        Some(h)
    }
}

#[cfg(test)]
mod tests {
    use super::testimg::*;
    use super::*;
    use std::io::Cursor;

    fn st(s: &Spec) -> Result<State, String> {
        // The volume does not start at 0 of the disk.
        let mut d = vec![0xAAu8; 1 << 16];
        d.extend(build(s));
        state(&mut Cursor::new(d), 1 << 16, LEN)
    }
    fn hib(s: Spec) -> Hibernation {
        st(&s).unwrap().hibernation
    }

    #[test]
    fn clean_and_dirty() {
        let s = st(&Spec::default()).unwrap();
        assert!(!s.dirty && s.hibernation == Hibernation::No && s.windows && s.label == "Disk C");
        assert!(!st(&Spec { data: true, ..Default::default() }).unwrap().windows);
        assert!(st(&Spec { vol_flags: 1, ..Default::default() }).unwrap().dirty);
        assert!(st(&Spec { vol_flags: 0x4000, ..Default::default() }).unwrap().dirty);
        assert!(!st(&Spec { vol_flags: 0x8000, ..Default::default() }).unwrap().dirty);
    }

    /// The volumes of the guest test (scripts/dualboot-fixture/windows-disk.py) are the ones tested here.
    /// `NTFS_WRITE=1 cargo test guest_test_volumes` writes them.
    #[test]
    fn guest_test_volumes() {
        let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/test/");
        for (name, spec) in [
            ("clean", Spec::default()),
            ("hibernated", Spec { hiber: header(b"hibr"), ..Default::default() }),
            ("dirty", Spec { vol_flags: 1, ..Default::default() }),
            // A volume of a hibernated Windows that is on another one.
            ("other", Spec { hiber: Some(vec![0; 64]), data: true, ..Default::default() }),
        ] {
            // One line for each 64 bytes that are not all zero.
            let rows = build(&spec).chunks(64).enumerate().filter(|(_, c)| c.iter().any(|&b| b != 0))
                .map(|(i, c)| format!("{:x} {}\n", i * 64, c.iter().map(|b| format!("{b:02x}")).collect::<String>())).collect::<String>();
            let file = format!("{dir}ntfs-{name}.hex");
            if std::env::var_os("NTFS_WRITE").is_some() { std::fs::write(&file, &rows).unwrap(); }
            assert!(std::fs::read_to_string(&file).unwrap() == rows, "{file} is old");
        }
    }

    #[test]
    fn free_space() {
        for bitmap_on_disk in [false, true] {
            let d = build(&Spec { bitmap_on_disk, ..Default::default() });
            assert_eq!(free(&mut Cursor::new(d), 0, LEN), Ok((255 - 100) * 4096));
        }
        // The bitmap is shorter than the volume.
        let mut d = build(&Spec { bitmap_on_disk: true, ..Default::default() });
        let rec = 30 * 4096 + 2 * 1024;
        let size = rec + 0x38 + 0x30;
        d[size] = 31;
        assert!(free(&mut Cursor::new(d), 0, LEN).unwrap_err().contains("size"));
    }

    #[test]
    fn hibernation_headers() {
        for (sig, want) in [
            (&b"hibr"[..], Hibernation::Yes),
            (b"HIBR", Hibernation::Yes),
            (b"RSTR", Hibernation::Yes),
            (b"\0\0\0\0x", Hibernation::Yes),
            (b"wake", Hibernation::No),
            (b"WAKE", Hibernation::No),
            (b"", Hibernation::No),
        ] {
            assert_eq!(hib(Spec { hiber: header(sig), ..Default::default() }), want, "{sig:?}");
            assert_eq!(hib(Spec { hiber: header(sig), subnode: true, ..Default::default() }), want, "{sig:?} in a sub-node");
        }
        assert_eq!(hib(Spec { hiber: Some(vec![0; 100]), ..Default::default() }), Hibernation::OtherVolume);
        // Bytes past the initialized size are stale disk content.
        assert_eq!(hib(Spec { hiber: header(b"hibr"), initialized: Some(0), ..Default::default() }), Hibernation::No);
        assert_eq!(hib(Spec { subnode: true, ..Default::default() }), Hibernation::No);
    }

    #[test]
    fn broken_volumes_are_errors() {
        assert!(st(&Spec { subnode: true, looped: true, ..Default::default() }).unwrap_err().contains("loop"));
        let good = build(&Spec::default());
        let run = |d: Vec<u8>, len| state(&mut Cursor::new(d), 0, len);
        assert!(run(good.clone(), LEN).is_ok());
        assert!(run(good.clone(), LEN / 2).is_err(), "volume larger than its partition");
        assert!(run(good[..LEN as usize / 8].to_vec(), LEN).is_err(), "cut off");
        // A torn root directory record (record 5 is the second one at cluster 30).
        let mut d = good.clone();
        d[30 * 4096 + 1024 + 510] ^= 1;
        assert!(run(d, LEN).unwrap_err().contains("torn"));
        // No byte of the metadata may cause a panic, whatever it holds.
        for (from, to) in [(0usize, 0x60), (30 * 4096, 31 * 4096), (40 * 4096, 41 * 4096)] {
            for i in from..to {
                for v in [0u8, 1, 0x7F, 0x80, 0xFF] {
                    let mut d = good.clone();
                    d[i] = v;
                    let _ = run(d, LEN);
                }
            }
        }
    }

    #[test]
    fn a_cluster_size_that_wraps_is_refused() {
        // 2^55 sectors of 512 bytes are 2^64 bytes.
        let mut d = build(&Spec::default());
        d[0x0D] = (256 - 55) as u8;
        assert!(state(&mut Cursor::new(d), 0, LEN).unwrap_err().contains("geometry"));
    }

    #[test]
    fn kinds() {
        let mut b = [0u8; 512];
        assert_eq!(kind(&b), Kind::Other);
        b[3..11].copy_from_slice(b"-FVE-FS-");
        assert_eq!(kind(&b), Kind::BitLocker);
        assert_eq!(kind(&[]), Kind::Other);
    }
}
