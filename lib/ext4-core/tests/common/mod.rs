//! A small ext2/ext4 image writer for the tests (one block group), a journal writer and a tree walker. It shares only the
//! checksum functions with the library.
#![allow(dead_code)]
use ext4_core::crc::crc32c;
use ext4_core::fs::{Fs, Options, ROOT_INO};
use ext4_core::sb::Kind;
use ext4_core::{BlockDev, Error, Result};
use std::collections::BTreeMap;

pub struct Mem(pub Vec<u8>);
impl BlockDev for Mem {
    fn len_bytes(&self) -> u64 { self.0.len() as u64 }
    fn read_at(&self, off: u64, buf: &mut [u8]) -> Result<()> {
        let o = usize::try_from(off).map_err(|_| Error::Io)?;
        let end = o.checked_add(buf.len()).ok_or(Error::Io)?;
        buf.copy_from_slice(self.0.get(o..end).ok_or(Error::Io)?);
        Ok(())
    }
}
impl BlockDev for &Mem {
    fn len_bytes(&self) -> u64 { (**self).len_bytes() }
    fn read_at(&self, off: u64, buf: &mut [u8]) -> Result<()> { (**self).read_at(off, buf) }
}

pub const EXT4: Options = Options { kind: Kind::Ext4, noload: false };
pub fn open(img: &[u8]) -> Result<Fs<Mem>> { Fs::open(Mem(img.to_vec()), EXT4) }

pub fn p16(b: &mut [u8], o: usize, v: u16) { b[o..o + 2].copy_from_slice(&v.to_le_bytes()); }
pub fn p32(b: &mut [u8], o: usize, v: u32) { b[o..o + 4].copy_from_slice(&v.to_le_bytes()); }
pub fn b32(b: &mut [u8], o: usize, v: u32) { b[o..o + 4].copy_from_slice(&v.to_be_bytes()); }
pub fn g32(b: &[u8], o: usize) -> u32 { u32::from_le_bytes(b[o..o + 4].try_into().unwrap()) }

pub const UUID: [u8; 16] = *b"ext4-core-tests!";
pub const IPG: u32 = 256;
pub const EXTENTS: u32 = 0x8_0000;

pub struct Img {
    pub b: Vec<u8>,
    pub bs: usize,
    pub isize: usize,
    pub csum: bool,
    pub extents: bool,
    pub next: u32,
    pub incompat: u32,
    pub ro: u32,
    pub compat: u32,
    itable: u32,
}

impl Img {
    pub fn new(bs: usize, blocks: usize, ext4: bool) -> Img {
        let fdb = (bs == 1024) as u32;
        let isize = if ext4 { 256 } else { 128 };
        let itable = fdb + 4;
        let next = itable + (IPG as usize * isize).div_ceil(bs) as u32;
        Img {
            b: vec![0; bs * blocks], bs, isize, csum: ext4, extents: ext4, next, itable,
            incompat: 2 | if ext4 { 0x40 } else { 0 }, ro: 1 | 2 | if ext4 { 0x400 | 8 | 0x40 } else { 0 }, compat: 0,
        }
    }
    pub fn seed(&self, ino: u32) -> u32 { crc32c(crc32c(crc32c(!0, &UUID), &ino.to_le_bytes()), &1u32.to_le_bytes()) }
    pub fn alloc(&mut self, n: u32) -> u32 { self.next += n; self.next - n }
    pub fn at(&self, blk: u32) -> usize { blk as usize * self.bs }
    pub fn write(&mut self, blk: u32, d: &[u8]) { let o = self.at(blk); self.b[o..o + d.len()].copy_from_slice(d); }
    pub fn inode_off(&self, ino: u32) -> usize { self.at(self.itable) + (ino as usize - 1) * self.isize }

    /// Write inode `ino` (generation 1); `body` is the attribute area.
    pub fn inode(&mut self, ino: u32, mode: u16, nlink: u16, size: u64, flags: u32, map: &[u8], body: &[u8]) {
        let mut i = vec![0u8; self.isize];
        p16(&mut i, 0, mode);
        p32(&mut i, 4, size as u32);
        p32(&mut i, 0x6C, (size >> 32) as u32);
        for (n, o) in [8usize, 0xC, 0x10].iter().enumerate() { p32(&mut i, *o, 1_600_000_000 + n as u32); }
        p16(&mut i, 0x1A, nlink);
        p32(&mut i, 0x1C, if map.len() == 60 && mode & 0o170000 != 0o120000 { 8 } else { 0 });
        p32(&mut i, 0x20, flags);
        p32(&mut i, 0x64, 1);
        i[0x28..0x28 + map.len()].copy_from_slice(map);
        if self.isize > 128 {
            p16(&mut i, 0x80, 32);
            p32(&mut i, 0x88, 123_456_789 << 2 | 1); // mtime: one era (2^32 s) later
            i[160..160 + body.len()].copy_from_slice(body);
        }
        let o = self.inode_off(ino);
        self.b[o..o + self.isize].copy_from_slice(&i);
        self.seal_inode(ino);
    }
    pub fn seal_inode(&mut self, ino: u32) {
        if !self.csum { return; }
        let (o, seed) = (self.inode_off(ino), self.seed(ino));
        let i = &mut self.b[o..o + self.isize];
        p16(i, 0x7C, 0);
        p16(i, 0x82, 0);
        let c = crc32c(seed, i);
        p16(i, 0x7C, c as u16);
        p16(i, 0x82, (c >> 16) as u16);
    }

    /// The 60 map bytes for file blocks -> volume blocks (any order of allocation, holes allowed).
    pub fn map(&mut self, ino: u32, m: &BTreeMap<u32, u32>) -> [u8; 60] {
        if self.extents { self.map_extents(ino, m) } else { self.map_blocks(m) }
    }
    fn map_blocks(&mut self, m: &BTreeMap<u32, u32>) -> [u8; 60] {
        let mut r = [0u8; 60];
        let per = self.bs as u64 / 4;
        for (l, p) in m {
            if *l < 12 { p32(&mut r, *l as usize * 4, *p); continue; }
            let mut rel = *l as u64 - 12;
            let mut level = 0u32;
            while rel >= per.pow(level + 1) { rel -= per.pow(level + 1); level += 1; }
            let slot = 48 + level as usize * 4;
            let mut t = g32(&r, slot);
            if t == 0 { t = self.alloc(1); p32(&mut r, slot, t); }
            for lv in (0..=level).rev() {
                let o = self.at(t) + (rel / per.pow(lv)) as usize * 4;
                rel %= per.pow(lv);
                if lv == 0 { p32(&mut self.b, o, *p); break; }
                t = g32(&self.b, o);
                if t == 0 { t = self.alloc(1); p32(&mut self.b, o, t); }
            }
        }
        r
    }
    fn map_extents(&mut self, ino: u32, m: &BTreeMap<u32, u32>) -> [u8; 60] {
        let mut ex: Vec<(u32, u16, u32)> = vec![];
        for (l, p) in m {
            match ex.last_mut() {
                Some(e) if e.0 + e.1 as u32 == *l && e.2 + e.1 as u32 == *p && e.1 < 32768 => e.1 += 1,
                _ => ex.push((*l, 1, *p)),
            }
        }
        self.extent_root(ino, &ex)
    }
    /// An extent tree of the entries (first, stored length, start): in the inode when they fit, else one level of blocks.
    pub fn extent_root(&mut self, ino: u32, ex: &[(u32, u16, u32)]) -> [u8; 60] {
        let head = |b: &mut [u8], n: usize, max: usize, depth: u16| { p16(b, 0, 0xF30A); p16(b, 2, n as u16); p16(b, 4, max as u16); p16(b, 6, depth); };
        let put = |b: &mut [u8], ex: &[(u32, u16, u32)]| for (i, e) in ex.iter().enumerate() {
            let o = 12 + i * 12;
            p32(b, o, e.0); p16(b, o + 4, e.1); p32(b, o + 8, e.2);
        };
        let mut r = [0u8; 60];
        if ex.len() <= 4 { head(&mut r, ex.len(), 4, 0); put(&mut r, ex); return r; }
        let max = (self.bs - 12) / 12;
        let max = if 12 + max * 12 + 4 > self.bs { max - 1 } else { max };
        let leaves: Vec<_> = ex.chunks(max.min(ex.len().div_ceil(4))).collect();
        head(&mut r, leaves.len(), 4, 1);
        for (i, l) in leaves.iter().enumerate() {
            let blk = self.alloc(1);
            let mut b = vec![0u8; self.bs];
            head(&mut b, l.len(), max, 0);
            put(&mut b, l);
            let c = crc32c(self.seed(ino), &b[..12 + max * 12]);
            p32(&mut b, 12 + max * 12, c);
            self.write(blk, &b);
            p32(&mut r, 12 + i * 12, l[0].0);
            p32(&mut r, 16 + i * 12, blk);
        }
        r
    }

    pub fn flags(&self) -> u32 { if self.extents { EXTENTS } else { 0 } }

    /// A regular file from (file block, content) pieces; `size` in bytes.
    pub fn file(&mut self, ino: u32, size: u64, pieces: &[(u32, Vec<u8>)]) {
        let mut m = BTreeMap::new();
        for (l, d) in pieces {
            let n = d.len().div_ceil(self.bs) as u32;
            let p = self.alloc(n);
            self.write(p, d);
            for i in 0..n { m.insert(l + i, p + i); }
        }
        let r = self.map(ino, &m);
        self.inode(ino, 0o100644, 1, size, self.flags(), &r, &[]);
    }

    pub fn dir_block(&self, ino: u32, ents: &[(u32, u8, &str)]) -> Vec<u8> {
        let mut b = vec![0u8; self.bs];
        let end = self.bs - if self.csum { 12 } else { 0 };
        let mut o = 0;
        for (i, (n, t, name)) in ents.iter().enumerate() {
            let len = if i + 1 == ents.len() { end - o } else { 8 + name.len().div_ceil(4) * 4 };
            p32(&mut b, o, *n);
            p16(&mut b, o + 4, len as u16);
            b[o + 6] = name.len() as u8;
            b[o + 7] = *t;
            b[o + 8..o + 8 + name.len()].copy_from_slice(name.as_bytes());
            o += len;
        }
        if self.csum {
            p16(&mut b, end + 4, 12);
            b[end + 7] = 0xDE;
            let c = crc32c(self.seed(ino), &b[..end]);
            p32(&mut b, end + 8, c);
        }
        b
    }
    pub fn dir(&mut self, ino: u32, parent: u32, ents: &[(u32, u8, &str)]) -> u32 {
        let mut v = vec![(ino, 2, "."), (parent, 2, "..")];
        v.extend_from_slice(ents);
        let b = self.dir_block(ino, &v);
        let p = self.alloc(1);
        self.write(p, &b);
        let r = self.map(ino, &BTreeMap::from([(0, p)]));
        self.inode(ino, 0o040755, 2, self.bs as u64, self.flags(), &r, &[]);
        p
    }

    pub fn superblock(&self) -> Vec<u8> {
        let mut s = vec![0u8; 1024];
        let log = self.bs.trailing_zeros() - 10;
        for (o, v) in [(0, IPG), (4, (self.b.len() / self.bs) as u32), (0xC, 100), (0x10, 50), (0x14, (self.bs == 1024) as u32), (0x18, log), (0x1C, log),
            (0x20, self.bs as u32 * 8), (0x24, self.bs as u32 * 8), (0x28, IPG), (0x4C, 1), (0x54, 11), (0x5C, self.compat), (0x60, self.incompat), (0x64, self.ro),
            (0xE0, if self.compat & 4 != 0 { 8 } else { 0 }), (0xEC, 0x1111), (0xF0, 0x2222), (0xF4, 0x3333), (0xF8, 0x4444), (0x160, 1)] {
            p32(&mut s, o, v);
        }
        p16(&mut s, 0x38, 0xEF53);
        p16(&mut s, 0x3A, 1);
        p16(&mut s, 0x58, self.isize as u16);
        s[0x68..0x78].copy_from_slice(&UUID);
        s[0xFC] = 1;
        s[0x175] = 1;
        let c = crc32c(!0, &s[..0x3FC]);
        p32(&mut s, 0x3FC, c);
        s
    }
    /// Superblock and group descriptor; the image is complete afterwards.
    pub fn finish(&mut self) -> Vec<u8> {
        let s = self.superblock();
        self.b[1024..2048].copy_from_slice(&s);
        let gdt = self.at((self.bs == 1024) as u32 + 1);
        let mut d = [0u8; 32];
        p32(&mut d, 0, self.itable - 2);
        p32(&mut d, 4, self.itable - 1);
        p32(&mut d, 8, self.itable);
        p16(&mut d, 0xC, 100);
        p16(&mut d, 0xE, 50);
        if self.csum {
            let c = crc32c(crc32c(crc32c(!0, &UUID), &0u32.to_le_bytes()), &d);
            p16(&mut d, 0x1E, c as u16);
        }
        self.b[gdt..gdt + 32].copy_from_slice(&d);
        self.b.clone()
    }
}

/// The journal of an image: inode 8, `len` blocks in one piece.
pub struct Jnl {
    pub start: u32,
    pub len: u32,
    pub pos: u32,
    pub seq: u32,
    pub inc: u32,
    pub compat: u32,
    sum: u32,
}
pub const J_MAGIC: u32 = 0xC03B_3998;
pub enum Rec<'a> {
    Block(u32, &'a [u8]),
    Revoke(u32),
}

impl Jnl {
    /// Create the inode and mark the volume as needing recovery; the log starts at ring block `pos`.
    pub fn new(im: &mut Img, len: u32, pos: u32, inc: u32, compat: u32) -> Jnl {
        let start = im.alloc(len);
        let m: BTreeMap<u32, u32> = (0..len).map(|i| (i, start + i)).collect();
        let r = im.map(8, &m);
        im.inode(8, 0o100600, 1, len as u64 * im.bs as u64, im.flags(), &r, &[]);
        im.compat |= 4;
        im.incompat |= 4;
        let j = Jnl { start, len, pos, seq: 0xFFFF_FFFE, inc, compat, sum: !0 };
        j.superblock(im, pos);
        j
    }
    pub fn superblock(&self, im: &mut Img, start: u32) {
        let mut b = vec![0u8; im.bs];
        for (o, v) in [(0, J_MAGIC), (4, 4), (12, im.bs as u32), (16, self.len), (20, 1), (24, self.seq), (28, start), (0x24, self.compat), (0x28, self.inc), (0x54, 4)] {
            b32(&mut b, o, v);
        }
        b[0x30..0x40].copy_from_slice(&UUID);
        if self.v23() {
            b[0x50] = 4;
            let c = crc32c(!0, &b[..1024]);
            b32(&mut b, 0xFC, c);
        }
        im.write(self.start, &b);
    }
    fn v23(&self) -> bool { self.inc & 0x18 != 0 }
    fn seed(&self) -> u32 { crc32c(!0, &UUID) }
    fn emit(&mut self, im: &mut Img, b: &[u8]) -> u32 {
        let at = self.start + self.pos;
        im.write(at, b);
        let last = self.len - if self.inc & 0x20 != 0 { 4 } else { 0 };
        self.pos = if self.pos + 1 >= last { 1 } else { self.pos + 1 };
        at
    }
    fn head(&self, im: &Img, ty: u32) -> Vec<u8> {
        let mut b = vec![0u8; im.bs];
        b32(&mut b, 0, J_MAGIC);
        b32(&mut b, 4, ty);
        b32(&mut b, 8, self.seq);
        b
    }
    fn tail(&self, b: &mut [u8]) {
        if self.v23() {
            let c = crc32c(self.seed(), b);
            let n = b.len();
            b32(b, n - 4, c);
        }
    }
    /// One transaction; returns the volume blocks written (descriptor or revoke blocks, data, commit) in order.
    pub fn tx(&mut self, im: &mut Img, recs: &[Rec], commit: bool) -> Vec<u32> {
        let mut out = vec![];
        self.sum = !0;
        let rev: Vec<u32> = recs.iter().filter_map(|r| if let Rec::Revoke(b) = r { Some(*b) } else { None }).collect();
        if !rev.is_empty() {
            let mut b = self.head(im, 5);
            let size = if self.inc & 2 != 0 { 8 } else { 4 };
            for (i, r) in rev.iter().enumerate() { b32(&mut b, 16 + i * size + size - 4, *r); }
            b32(&mut b, 12, (16 + rev.len() * size) as u32);
            self.tail(&mut b);
            out.push(self.emit(im, &b));
        }
        let data: Vec<(u32, Vec<u8>)> = recs.iter().filter_map(|r| if let Rec::Block(h, d) = r { Some((*h, d.to_vec())) } else { None }).collect();
        if !data.is_empty() {
            let mut b = self.head(im, 1);
            let mut o = 12;
            let mut blocks = vec![];
            for (i, (home, d)) in data.iter().enumerate() {
                let mut d = d.clone();
                d.resize(im.bs, 0);
                let mut fl = if i > 0 { 2 } else { 0 } | if i + 1 == data.len() { 8 } else { 0 };
                if d[..4] == J_MAGIC.to_be_bytes() { d[..4].fill(0); fl |= 1; }
                let c = crc32c(crc32c(self.seed(), &self.seq.to_be_bytes()), &d);
                b32(&mut b, o, *home);
                if self.inc & 0x10 != 0 {
                    b32(&mut b, o + 4, fl);
                    b32(&mut b, o + 12, c);
                    o += 16;
                } else {
                    if self.inc & 8 != 0 { b[o + 4..o + 6].copy_from_slice(&(c as u16).to_be_bytes()); }
                    b[o + 6..o + 8].copy_from_slice(&(fl as u16).to_be_bytes());
                    o += 8 + if self.inc & 2 != 0 { 4 } else { 0 } + if self.inc & 8 != 0 { 2 } else { 0 };
                }
                if i == 0 { b[o..o + 16].copy_from_slice(&UUID); o += 16; }
                blocks.push(d);
            }
            self.tail(&mut b);
            self.sum = ext4_core::crc::crc32_be(self.sum, &b);
            out.push(self.emit(im, &b));
            for d in blocks {
                self.sum = ext4_core::crc::crc32_be(self.sum, &d);
                out.push(self.emit(im, &d));
            }
        }
        if commit {
            let mut b = self.head(im, 2);
            b32(&mut b, 0x34, 1_600_000_000);
            if self.v23() {
                let c = crc32c(self.seed(), &b);
                b32(&mut b, 16, c);
            } else if self.compat & 1 != 0 {
                b[12] = 1;
                b[13] = 4;
                let s = self.sum;
                b32(&mut b, 16, s);
            }
            out.push(self.emit(im, &b));
            self.seq = self.seq.wrapping_add(1);
        }
        out
    }
}

/// Everything a volume shows below `ino`: path -> (mode, size, content or target).
pub fn walk<D: BlockDev>(fs: &Fs<D>) -> Result<BTreeMap<String, (u16, u64, Vec<u8>)>> { walk_max(fs, 64 << 20) }
/// The same, reading at most `max` bytes of each file.
pub fn walk_max<D: BlockDev>(fs: &Fs<D>, max: u64) -> Result<BTreeMap<String, (u16, u64, Vec<u8>)>> {
    let mut out = BTreeMap::new();
    let mut todo = vec![(String::new(), ROOT_INO, 0)];
    let mut budget = 200_000u32;
    while let Some((path, ino, depth)) = todo.pop() {
        let dir = fs.inode(ino)?;
        let mut names = vec![];
        fs.readdir(&dir, 0, &mut |n, i, _, _| { names.push((n.to_vec(), i)); true })?;
        for (n, i) in names {
            if n == b"." || n == b".." { continue; }
            budget = budget.checked_sub(1).ok_or(Error::Corrupt("test: endless tree"))?;
            if fs.lookup(&dir, &n)? != i { return Err(Error::Corrupt("lookup and listing differ")); }
            let p = format!("{path}/{}", String::from_utf8_lossy(&n));
            let ip = fs.inode(i)?;
            let data = if ip.is_dir() {
                if depth > 40 { return Err(Error::Corrupt("test: too deep")); }
                todo.push((p.clone(), i, depth + 1));
                vec![]
            } else if ip.is_symlink() {
                fs.readlink(&ip)?
            } else if ip.is_reg() {
                let mut v = vec![0xAAu8; ip.size.min(max) as usize];
                let n = fs.read(&ip, 0, &mut v)?;
                assert_eq!(n, v.len());
                v
            } else {
                vec![]
            };
            out.insert(p, (ip.mode, if ip.is_dir() { 0 } else { ip.size }, data));
        }
    }
    Ok(out)
}

/// Fast commit blocks, laid out as Linux does it.
pub struct Fc {
    pub b: Vec<u8>,
    bs: usize,
    tid: u32,
    /// Checksum of the finished blocks since the last tail.
    sum: u32,
    /// Where the current block's checksum starts to count.
    from: usize,
}
impl Fc {
    pub fn new(bs: usize, tid: u32) -> Fc {
        let mut f = Fc { b: vec![], bs, tid, sum: 0, from: 0 };
        f.tag(9, &[&0u32.to_le_bytes()[..], &tid.to_le_bytes()].concat());
        f
    }
    /// Room for a tag with `len` bytes of value and another head after it.
    fn room(&mut self, len: usize) {
        let left = self.bs - self.b.len() % self.bs;
        if left < len + 8 {
            let pad = left - 4;
            self.b.extend([7, 0, pad as u8, (pad >> 8) as u8]);
            self.b.resize(self.b.len() + pad, 0);
            self.sum = crc32c(self.sum, &self.b[self.from..]);
            self.from = self.b.len();
        }
    }
    pub fn tag(&mut self, t: u16, v: &[u8]) {
        self.room(v.len());
        self.b.extend(t.to_le_bytes());
        self.b.extend((v.len() as u16).to_le_bytes());
        self.b.extend(v);
    }
    pub fn commit(&mut self) {
        self.room(8);
        let len = self.bs - self.b.len() % self.bs - 4;
        self.b.extend([8, 0, len as u8, (len >> 8) as u8]);
        self.b.extend(self.tid.to_le_bytes());
        let c = crc32c(self.sum, &self.b[self.from..]);
        self.b.extend(c.to_le_bytes());
        self.b.resize(self.b.len().next_multiple_of(self.bs), 0);
        (self.sum, self.from) = (0, self.b.len());
    }
    pub fn add(&mut self, ino: u32, lblk: u32, len: u16, p: u32) {
        let mut v = [0; 16];
        p32(&mut v, 0, ino);
        p32(&mut v, 4, lblk);
        p16(&mut v, 8, len);
        p32(&mut v, 12, p);
        self.tag(1, &v);
    }
    pub fn del(&mut self, ino: u32, lblk: u32, len: u32) {
        self.tag(2, &[ino, lblk, len].iter().flat_map(|x| x.to_le_bytes()).collect::<Vec<_>>());
    }
    fn dentry(&mut self, t: u16, dir: u32, name: &str, ino: u32) { self.tag(t, &[&dir.to_le_bytes()[..], &ino.to_le_bytes(), name.as_bytes()].concat()); }
    pub fn create(&mut self, dir: u32, name: &str, ino: u32) { self.dentry(3, dir, name, ino); }
    pub fn link(&mut self, dir: u32, name: &str, ino: u32) { self.dentry(4, dir, name, ino); }
    pub fn unlink(&mut self, dir: u32, name: &str, ino: u32) { self.dentry(5, dir, name, ino); }
    /// The first 160 bytes of an inode, without a checksum, as Linux logs them.
    pub fn inode(&mut self, ino: u32, gen: u32, mode: u16, nlink: u16, size: u32, flags: u32, map: &[u8]) {
        let mut v = vec![0u8; 4 + 160];
        p32(&mut v, 0, ino);
        let i = &mut v[4..];
        p16(i, 0, mode);
        p32(i, 4, size);
        for o in [8, 0xC, 0x10] { p32(i, o, 1_600_000_000); }
        p16(i, 0x1A, nlink);
        p32(i, 0x20, flags);
        i[0x28..0x28 + map.len()].copy_from_slice(map);
        p32(i, 0x64, gen);
        p16(i, 0x80, 32);
        self.tag(6, &v);
    }
}
