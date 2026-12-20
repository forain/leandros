#![allow(dead_code)]
//! A small exFAT writer for tests: fills the root of an image made by mkfs.exfat with files and
//! directories (contiguous with NoFatChain, contiguous with a FAT chain, or fragmented). fsck.exfat is the
//! check that what it writes is valid.
use super::*;
use fat_core::exfat::*;
use fat_core::Fs as _;

use std::path::Path;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Mode {
    ContigNfc,
    ContigChain,
    Frag,
}
pub enum XKind {
    /// `valid`: valid data length; bytes of the clusters beyond it are filled with 0xAA on the image.
    File { data: Vec<u8>, mode: Mode, valid: Option<u64> },
    Dir { kids: Vec<XNode>, mode: Mode },
}
pub struct XNode {
    pub name: String,
    pub kind: XKind,
}
pub fn file(name: &str, data: Vec<u8>, mode: Mode) -> XNode {
    XNode { name: name.into(), kind: XKind::File { data, mode, valid: None } }
}
pub fn dir(name: &str, kids: Vec<XNode>, mode: Mode) -> XNode {
    XNode { name: name.into(), kind: XKind::Dir { kids, mode } }
}

struct B {
    img: Vec<u8>,
    g: ExfatGeometry,
    used: Vec<bool>,
    bm_off: u64,
    fats: Vec<u64>,
    up: Upcase,
}

fn le32(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes(b[o..o + 4].try_into().unwrap())
}

impl B {
    fn coff(&self, c: u32) -> usize {
        (self.g.heap_off + (c as u64 - 2) * self.g.cluster_size) as usize
    }
    fn alloc(&mut self, n: usize, mode: Mode) -> Vec<u32> {
        let free: Vec<u32> = (0..self.used.len()).filter(|i| !self.used[*i]).map(|i| i as u32 + 2).collect();
        let pick: Vec<u32> = match mode {
            Mode::ContigNfc | Mode::ContigChain => {
                let mut best = None;
                'o: for i in 0..free.len() {
                    if i + n > free.len() {
                        break;
                    }
                    for k in 1..n {
                        if free[i + k] != free[i] + k as u32 {
                            continue 'o;
                        }
                    }
                    best = Some(free[i..i + n].to_vec());
                    break;
                }
                best.expect("no contiguous run")
            }
            Mode::Frag => {
                let spaced: Vec<u32> = free.iter().step_by(2).copied().collect();
                if spaced.len() >= n {
                    spaced[..n].to_vec()
                } else {
                    free[..n].to_vec()
                }
            }
        };
        for c in &pick {
            self.used[*c as usize - 2] = true;
        }
        pick
    }
    fn write_chain(&mut self, chain: &[u32]) {
        for (i, c) in chain.iter().enumerate() {
            let next = chain.get(i + 1).copied().unwrap_or(0xffff_ffff);
            for f in self.fats.clone() {
                let o = (f + *c as u64 * 4) as usize;
                self.img[o..o + 4].copy_from_slice(&next.to_le_bytes());
            }
        }
    }
    fn make_set(&self, name: &str, attr: u16, first: u32, size: u64, valid: u64, nfc: bool) -> Vec<[u8; 32]> {
        let u: Vec<u16> = name.encode_utf16().collect();
        assert!(!u.is_empty() && u.len() <= 255);
        let nn = u.len().div_ceil(15);
        let mut set = vec![0u8; (nn + 2) * 32];
        set[0] = 0x85;
        set[1] = (nn + 1) as u8;
        set[4..6].copy_from_slice(&attr.to_le_bytes());
        let d = (41u32 << 9) | (6 << 5) | 15;
        let t = (13u32 << 11) | (45 << 5) | 15;
        let ts = d << 16 | t;
        set[8..12].copy_from_slice(&ts.to_le_bytes());
        set[12..16].copy_from_slice(&(ts + (1 << 16)).to_le_bytes());
        set[16..20].copy_from_slice(&ts.to_le_bytes());
        set[20] = 120;
        set[21] = 5;
        set[22] = 0x80 | 4;
        set[23] = 0x80 | 0x7c;
        set[32] = 0xc0;
        set[33] = 1 | if nfc { 2 } else { 0 };
        set[35] = u.len() as u8;
        set[36..38].copy_from_slice(&self.up.name_hash(&u).to_le_bytes());
        set[40..48].copy_from_slice(&valid.to_le_bytes());
        set[52..56].copy_from_slice(&first.to_le_bytes());
        set[56..64].copy_from_slice(&size.to_le_bytes());
        for i in 0..nn {
            let o = (2 + i) * 32;
            set[o] = 0xc1;
            for k in 0..15 {
                let ch = u.get(i * 15 + k).copied().unwrap_or(0);
                set[o + 2 + k * 2..o + 4 + k * 2].copy_from_slice(&ch.to_le_bytes());
            }
        }
        let cs = set_checksum(&set);
        set[2..4].copy_from_slice(&cs.to_le_bytes());
        set.chunks(32).map(|c| c.try_into().unwrap()).collect()
    }
    fn entries(&mut self, kids: &[XNode]) -> Vec<[u8; 32]> {
        let cs = self.g.cluster_size as usize;
        let mut out = Vec::new();
        for k in kids {
            match &k.kind {
                XKind::File { data, mode, valid } => {
                    let n = data.len().div_ceil(cs);
                    let (first, nfc) = if n == 0 {
                        (0, false)
                    } else {
                        let chain = self.alloc(n, *mode);
                        let nfc = *mode == Mode::ContigNfc;
                        if !nfc {
                            self.write_chain(&chain);
                        }
                        let v = valid.unwrap_or(data.len() as u64) as usize;
                        for (i, c) in chain.iter().enumerate() {
                            let o = self.coff(*c);
                            for j in 0..cs {
                                let p = i * cs + j;
                                self.img[o + j] = if p < data.len() && p < v {
                                    data[p]
                                } else if p >= v {
                                    0xaa
                                } else {
                                    0
                                };
                            }
                        }
                        (chain[0], nfc)
                    };
                    let v = valid.unwrap_or(data.len() as u64);
                    out.extend(self.make_set(&k.name, 0x20, first, data.len() as u64, v, nfc));
                }
                XKind::Dir { kids: sub, mode } => {
                    let ents = self.entries(sub);
                    let n = (ents.len().max(1) * 32).div_ceil(cs);
                    let chain = self.alloc(n, *mode);
                    let nfc = *mode == Mode::ContigNfc;
                    if !nfc {
                        self.write_chain(&chain);
                    }
                    for (i, c) in chain.iter().enumerate() {
                        let o = self.coff(*c);
                        self.img[o..o + cs].fill(0);
                        for (j, e) in ents.iter().enumerate().skip(i * cs / 32).take(cs / 32) {
                            let p = o + (j - i * cs / 32) * 32;
                            self.img[p..p + 32].copy_from_slice(e);
                        }
                    }
                    let size = (n * cs) as u64;
                    out.extend(self.make_set(&k.name, 0x10, chain[0], size, size, nfc));
                }
            }
        }
        out
    }
}

pub struct Built {
    pub allocated: u64,
}

/// Add `root` to the empty file system in image file `path` (made by mkfs.exfat).
pub fn build(path: &Path, root: &[XNode]) -> Built {
    let img = std::fs::read(path).unwrap();
    let (g, up) = {
        let v = ExfatVolume::open(&img[..]).expect("open fresh exFAT image");
        (v.geometry().clone(), v.upcase().clone())
    };
    let cs = g.cluster_size as usize;
    let heap = g.heap_off as usize;
    let rootc = g.root_cluster;
    // bitmap location from the root directory
    let ro = heap + (rootc as usize - 2) * cs;
    let mut existing: Vec<[u8; 32]> = Vec::new();
    let mut bm = None;
    for i in 0..cs / 32 {
        let s: [u8; 32] = img[ro + i * 32..ro + i * 32 + 32].try_into().unwrap();
        if s[0] == 0 {
            break;
        }
        if s[0] == 0x81 {
            bm = Some((le32(&s, 20), u64::from_le_bytes(s[24..32].try_into().unwrap())));
        }
        existing.push(s);
    }
    let (bmc, bml) = bm.expect("bitmap entry");
    let bm_off = heap as u64 + (bmc as u64 - 2) * g.cluster_size;
    let mut used = vec![false; g.cluster_count as usize];
    for (i, u) in used.iter_mut().enumerate() {
        *u = img[bm_off as usize + i / 8] >> (i % 8) & 1 != 0;
    }
    let fat0 = if g.num_fats == 2 && g.flags & 1 == 1 { g.fat_off - g.fat_bytes } else { g.fat_off };
    let mut fats = vec![fat0];
    if g.num_fats == 2 {
        fats.push(fat0 + g.fat_bytes);
    }
    let mut b = B { img, g: g.clone(), used, bm_off, fats, up };
    let mut ents = existing;
    ents.extend(b.entries(root));
    // root directory: its first cluster plus as many as needed
    let n = (ents.len() * 32).div_ceil(cs).max(1);
    let mut chain = vec![rootc];
    if n > 1 {
        let extra = b.alloc(n - 1, Mode::Frag);
        chain.extend(extra);
    }
    b.write_chain(&chain);
    for (i, c) in chain.iter().enumerate() {
        let o = b.coff(*c);
        b.img[o..o + cs].fill(0);
        for (j, e) in ents.iter().enumerate().skip(i * cs / 32).take(cs / 32) {
            let p = o + (j - i * cs / 32) * 32;
            b.img[p..p + 32].copy_from_slice(e);
        }
    }
    // bitmap back
    for i in 0..bml as usize {
        b.img[b.bm_off as usize + i] = 0;
    }
    let mut alloc = 0;
    for (i, u) in b.used.iter().enumerate() {
        if *u {
            b.img[b.bm_off as usize + i / 8] |= 1 << (i % 8);
            alloc += 1;
        }
    }
    std::fs::write(path, &b.img).unwrap();
    Built { allocated: alloc }
}

/// Recompute the boot region checksum in sector 11 of an image held in memory.
pub fn fix_boot_checksum(img: &mut [u8], bps: usize) {
    let mut cs = 0u32;
    for i in 0..11 * bps {
        if i == 106 || i == 107 || i == 112 {
            continue;
        }
        cs = (cs << 31 | cs >> 1).wrapping_add(img[i] as u32);
    }
    for j in 0..bps / 4 {
        img[11 * bps + j * 4..11 * bps + j * 4 + 4].copy_from_slice(&cs.to_le_bytes());
    }
}

// ---- image construction shared by the exFAT tests
use std::path::PathBuf;
use std::process::Command;
pub fn modes(i: usize) -> Mode {
    [Mode::ContigNfc, Mode::ContigChain, Mode::Frag][i % 3]
}

/// XNodes mirroring a host directory.
pub fn nodes(dir: &Path, n: &mut usize) -> Vec<XNode> {
    let mut ents: Vec<_> = std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().path()).collect();
    ents.sort();
    let mut out = Vec::new();
    for p in ents {
        *n += 1;
        let name = p.file_name().unwrap().to_string_lossy().to_string();
        if p.is_dir() {
            out.push(dir_node(&name, nodes(&p, n), modes(*n)));
        } else {
            out.push(file(&name, std::fs::read(&p).unwrap(), modes(*n)));
        }
    }
    out
}
pub fn dir_node(name: &str, kids: Vec<XNode>, m: Mode) -> XNode {
    dir(name, kids, m)
}

pub fn mkimg(tag: &str, sec: u32, cluster: u32, mb: u64, many: bool) -> (PathBuf, PathBuf, Built) {
    let d = work(tag);
    let src = d.join("src");
    source_tree(&src, cluster as usize);
    if !many {
        std::fs::remove_dir_all(src.join("many")).unwrap();
    }
    let img = d.join("img");
    let f = std::fs::File::create(&img).unwrap();
    f.set_len(mb << 20).unwrap();
    drop(f);
    run(Command::new("mkfs.exfat")
        .args(["-s", &sec.to_string(), "-c", &cluster.to_string(), "-L", "FATCORE"])
        .arg(&img));
    let mut n = 0;
    let built = build(&img, &nodes(&src, &mut n));
    (d, img, built)
}

