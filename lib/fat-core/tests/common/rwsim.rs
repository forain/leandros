#![allow(dead_code)]
//! For the tests of the writer: a memory device that records what is written and flushed (for power cuts), empty volumes made
//! without tools, the steps a page cache does around `RwFs`, and a checker that finds clusters used twice or not marked.
use super::*;
use fat_core::exfat::ExfatVolume;
use fat_core::fat::FatVolume;
use fat_core::name::str_to_utf16;
use fat_core::rw::{Config, Event, RwFs, Seg};
use fat_core::{BlockDevMut, Volume};
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::rc::Rc;

pub enum Ev {
    Write(u64, Vec<u8>),
    Flush,
}
#[derive(Default)]
pub struct Sim {
    pub img: Vec<u8>,
    pub log: Vec<Ev>,
    pub record: bool,
    /// Requests until every one fails.
    pub fuse: Option<u64>,
    pub sector: usize,
    /// Read requests so far.
    pub reads: std::cell::Cell<u64>,
}
#[derive(Clone)]
pub struct SimDev(pub Rc<RefCell<Sim>>);
impl SimDev {
    pub fn new(img: Vec<u8>, sector: usize) -> SimDev {
        SimDev(Rc::new(RefCell::new(Sim { img, sector, ..Default::default() })))
    }
    pub fn image(&self) -> Vec<u8> {
        self.0.borrow().img.clone()
    }
}
impl Sim {
    fn step(&mut self) -> Result<()> {
        match &mut self.fuse {
            Some(0) => Err(Error::Io),
            Some(n) => {
                *n -= 1;
                Ok(())
            }
            None => Ok(()),
        }
    }
}
impl BlockDev for SimDev {
    fn len_bytes(&self) -> u64 {
        self.0.borrow().img.len() as u64
    }
    fn read_at(&self, off: u64, buf: &mut [u8]) -> Result<()> {
        let s = self.0.borrow();
        s.reads.set(s.reads.get() + 1);
        s.img.read_at(off, buf)
    }
}
impl BlockDevMut for SimDev {
    fn write_at(&self, off: u64, buf: &[u8]) -> Result<()> {
        let mut s = self.0.borrow_mut();
        s.step()?;
        assert!(off as usize % s.sector == 0 && buf.len() % s.sector == 0 && !buf.is_empty(), "write of {} bytes at {}", buf.len(), off);
        let o = off as usize;
        s.img.get_mut(o..o + buf.len()).expect("write past the end").copy_from_slice(buf);
        if s.record {
            s.log.push(Ev::Write(off, buf.to_vec()));
        }
        Ok(())
    }
    fn flush(&self) -> Result<()> {
        let mut s = self.0.borrow_mut();
        s.step()?;
        if s.record {
            s.log.push(Ev::Flush);
        }
        Ok(())
    }
}

/// An empty FAT volume.
pub fn empty_fat(ft: u32, bps: u32, spc: u32, count: u32) -> Vec<u8> {
    let (b, total) = make_boot(ft, bps, spc, count, None);
    let mut img = vec![0u8; total as usize];
    img[..512].copy_from_slice(&b);
    // extended boot signature, volume id, label and type, as every formatter writes them
    let x = if ft == 32 { 66 } else { 38 };
    img[x] = 0x29;
    img[x + 1..x + 5].copy_from_slice(&[0x78, 0x56, 0x34, 0x12]);
    img[x + 5..x + 16].copy_from_slice(b"NO NAME    ");
    img[x + 16..x + 24].copy_from_slice(format!("FAT{}   ", ft).as_bytes());
    let g = FatVolume::open(&img[..]).unwrap().geometry().clone();
    let head: &[u8] = match ft {
        12 => &[0xf8, 0xff, 0xff],
        16 => &[0xf8, 0xff, 0xff, 0xff],
        _ => &[0xf8, 0xff, 0xff, 0x0f, 0xff, 0xff, 0xff, 0x0f, 0xff, 0xff, 0xff, 0x0f],
    };
    for k in 0..2 {
        let o = (g.fat_off + k * g.fat_bytes()) as usize;
        img[o..o + head.len()].copy_from_slice(head);
    }
    if ft == 32 {
        let bs = bps as usize;
        let i = &mut img[bs..2 * bs];
        i[..4].copy_from_slice(&0x4161_5252u32.to_le_bytes());
        i[484..488].copy_from_slice(&0x6141_7272u32.to_le_bytes());
        i[488..492].copy_from_slice(&(count - 1).to_le_bytes());
        i[492..496].copy_from_slice(&3u32.to_le_bytes());
        i[510..512].copy_from_slice(&[0x55, 0xaa]);
        let (a, z) = img.split_at_mut(6 * bs);
        z[..2 * bs].copy_from_slice(&a[..2 * bs]);
    }
    img
}

/// An empty exFAT volume with a small up-case table (ASCII, Latin-1), `count` clusters.
pub fn empty_exfat(bps: u32, spc: u32, count: u32) -> Vec<u8> {
    let (bs, cs) = (bps as usize, (bps * spc) as usize);
    let fat_off = 24usize.next_multiple_of(spc as usize);
    let fat_len = ((count as usize + 2) * 4).div_ceil(bs).next_multiple_of(spc as usize);
    let heap = fat_off + fat_len;
    let total = heap + count as usize * spc as usize;
    let mut img = vec![0u8; total * bs];
    img[..11].copy_from_slice(b"\xeb\x76\x90EXFAT   ");
    let mut p = |o: usize, v: &[u8]| img[o..o + v.len()].copy_from_slice(v);
    // the table: ranges that do not change are written as (0xffff, count)
    let mut up: Vec<u16> = Vec::new();
    let map = |c: u32| -> u16 {
        match c {
            0x61..=0x7a | 0xe0..=0xf6 | 0xf8..=0xfe => c as u16 - 32,
            _ => c as u16,
        }
    };
    up.extend((0..0x100).map(map));
    up.extend([0xffff, 0xff00]);
    let up: Vec<u8> = up.iter().flat_map(|c| c.to_le_bytes()).collect();
    let bm_len = (count as usize).div_ceil(8);
    let bmc = bm_len.div_ceil(cs) as u32;
    let upc = up.len().div_ceil(cs) as u32;
    let root = 2 + bmc + upc;
    p(72, &(total as u64).to_le_bytes());
    p(80, &(fat_off as u32).to_le_bytes());
    p(84, &(fat_len as u32).to_le_bytes());
    p(88, &(heap as u32).to_le_bytes());
    p(92, &count.to_le_bytes());
    p(96, &root.to_le_bytes());
    p(100, &0x1234_5678u32.to_le_bytes());
    p(104, &[0, 1]);
    p(108, &[bps.trailing_zeros() as u8, spc.trailing_zeros() as u8, 1, 0x80, 0xff]);
    p(510, &[0x55, 0xaa]);
    for i in 1..9 {
        p(i * bs + bs - 4, &[0, 0, 0x55, 0xaa]);
    }
    let cl = |c: u32| heap * bs + (c as usize - 2) * cs;
    for c in 0..root - 2 + 1 {
        p(cl(2) + c as usize / 8, &[((1u32 << (c % 8 + 1)) - 1) as u8]);
    }
    p(cl(2 + bmc), &up);
    let fat = fat_off * bs;
    p(fat, &0xffff_fff8u32.to_le_bytes());
    p(fat + 4, &[0xff; 4]);
    for (a, n) in [(2, bmc), (2 + bmc, upc), (root, 1)] {
        for i in 0..n {
            p(fat + (a + i) as usize * 4, &if i + 1 == n { u32::MAX } else { a + i + 1 }.to_le_bytes());
        }
    }
    let r = cl(root);
    p(r, &[0x83, 0]);
    p(r + 32, &[0x81]);
    p(r + 32 + 20, &2u32.to_le_bytes());
    p(r + 32 + 24, &(bm_len as u64).to_le_bytes());
    p(r + 64, &[0x82]);
    let sum = up.iter().fold(0u32, |s, b| s.rotate_right(1).wrapping_add(*b as u32));
    p(r + 64 + 4, &sum.to_le_bytes());
    p(r + 64 + 20, &(2 + bmc).to_le_bytes());
    p(r + 64 + 24, &(up.len() as u64).to_le_bytes());
    super::exfat_build::fix_boot_checksum(&mut img, bs);
    let boot = img[..12 * bs].to_vec();
    img[12 * bs..24 * bs].copy_from_slice(&boot);
    img
}

pub fn u(s: &str) -> Vec<u16> {
    str_to_utf16(s)
}

/// The volume with what the server does around it.
pub struct Vfs {
    pub fs: RwFs<SimDev>,
    pub dev: SimDev,
    pub now: i64,
    /// Write the gap of a file only when it is synced (the page cache), not at once.
    pub lazy: bool,
    /// The page cache: pages written but not on the device, by inode and page number. `None`: written through.
    pub cache: Option<BTreeMap<(u64, u64), Vec<u8>>>,
}
const PAGE: u64 = 4096;
impl Vfs {
    pub fn open(img: Vec<u8>, sector: usize, exfat: bool) -> Vfs {
        let dev = SimDev::new(img, sector);
        let fs = RwFs::open(dev.clone(), 512, exfat, Config::default()).expect("open for writing");
        Vfs { fs, dev, now: 1_766_000_000_000_000_000, lazy: true, cache: None }
    }
    pub fn walk(&mut self, path: &str) -> Result<u64> {
        let mut i = fat_core::rw::ROOT;
        for c in path.split('/').filter(|c| !c.is_empty()) {
            i = self.fs.lookup(i, &u(c))?.0;
        }
        Ok(i)
    }
    pub fn split(&mut self, path: &str) -> Result<(u64, Vec<u16>)> {
        let (d, n) = path.rsplit_once('/').unwrap();
        Ok((self.walk(d)?, u(n)))
    }
    pub fn tick(&mut self) -> i64 {
        assert_eq!(self.fs.counted_runs(), self.fs.map_runs(), "the count of the cluster maps is wrong");
        self.now += 1_000_000_000;
        self.now
    }
    pub fn create(&mut self, path: &str) -> Result<u64> {
        let (d, n) = self.split(path)?;
        let t = self.tick();
        self.fs.create(d, &n, false, t)
    }
    pub fn mkdir(&mut self, path: &str) -> Result<u64> {
        let (d, n) = self.split(path)?;
        let t = self.tick();
        self.fs.create(d, &n, true, t)
    }
    pub fn unlink(&mut self, path: &str) -> Result<()> {
        let (d, n) = self.split(path)?;
        let t = self.tick();
        self.fs.unlink(d, &n, false, t)?;
        self.forget();
        Ok(())
    }
    pub fn rmdir(&mut self, path: &str) -> Result<()> {
        let (d, n) = self.split(path)?;
        let t = self.tick();
        self.fs.unlink(d, &n, true, t)?;
        self.forget();
        Ok(())
    }
    pub fn rename(&mut self, a: &str, b: &str) -> Result<()> {
        let (od, on) = self.split(a)?;
        let (nd, nn) = self.split(b)?;
        let t = self.tick();
        self.fs.rename(od, &on, nd, &nn, false, t)?;
        self.forget();
        Ok(())
    }
    pub fn put(&mut self, ino: u64) {
        self.fs.put(ino);
        self.forget();
    }
    /// Pages of files that are gone, before their numbers are given away again.
    fn forget(&mut self) {
        let Some(c) = &mut self.cache else { return };
        for e in self.fs.take_events() {
            if let Event::Gone(i) = e {
                c.retain(|k, _| k.0 != i);
            }
        }
    }
    pub fn truncate(&mut self, ino: u64, size: u64) -> Result<()> {
        let t = self.tick();
        self.fs.truncate(ino, size, t)?;
        if let Some(c) = &mut self.cache {
            c.retain(|k, _| k.0 != ino || k.1 * PAGE < size);
            if let Some(p) = c.get_mut(&(ino, size / PAGE)) {
                p[(size % PAGE) as usize..].fill(0);
            }
        }
        Ok(())
    }
    /// One step of the write-back of file `ino`: a part of the gap below its first page (`max` bytes), or that page.
    /// False: nothing was left to do.
    pub fn write_back(&mut self, ino: u64, max: u64) -> Result<bool> {
        let first = self.cache.as_ref().and_then(|c| c.range((ino, 0)..=(ino, u64::MAX)).next().map(|(k, _)| k.1));
        let size = self.fs.size(ino)?;
        let Some(pg) = first else { return self.fs.fill_gap(ino, size, max) };
        if self.fs.fill_gap(ino, pg * PAGE, max)? {
            return Ok(true);
        }
        let p = self.cache.as_mut().unwrap().remove(&(ino, pg)).unwrap();
        let n = (size - pg * PAGE).min(PAGE) as usize;
        self.put_data(ino, pg * PAGE, &p[..n])?;
        Ok(true)
    }
    /// Files with pages that are not on the device.
    pub fn unwritten(&self) -> BTreeSet<u64> {
        self.cache.iter().flat_map(|c| c.keys().map(|k| k.0)).collect()
    }
    /// Write through to the device, sector by sector as the page cache would.
    pub fn write(&mut self, ino: u64, off: u64, data: &[u8]) -> Result<usize> {
        let t = self.tick();
        let (_, n) = self.fs.begin_write(ino, off, data.len() as u64)?;
        if self.cache.is_some() {
            let old = self.read(ino)?;
            let mut at = off;
            while at < off + n {
                let (pg, o) = (at / PAGE, (at % PAGE) as usize);
                let k = ((PAGE as usize) - o).min((off + n - at) as usize);
                let p = self.cache.as_mut().unwrap().entry((ino, pg)).or_insert_with(|| {
                    let mut p: Vec<u8> = old.iter().skip((pg * PAGE) as usize).take(PAGE as usize).copied().collect();
                    p.resize(PAGE as usize, 0);
                    p
                });
                let from = (at - off) as usize;
                p[o..o + k].copy_from_slice(&data[from..from + k]);
                at += k as u64;
            }
            self.fs.end_write(ino, Some(off + n), t);
            return Ok(n as usize);
        }
        let r = self.put_data(ino, off, &data[..n as usize]);
        self.fs.end_write(ino, r.is_ok().then_some(off + n), t);
        r.map(|_| n as usize)
    }
    fn put_data(&mut self, ino: u64, off: u64, data: &[u8]) -> Result<()> {
        while self.fs.fill_gap(ino, off, 1 << 20)? {}
        let ss = self.dev.0.borrow().sector as u64;
        let end = off + data.len() as u64;
        let mut at = off / ss * ss;
        while at < end {
            let mut seg = [Seg::default(); 3];
            let n = self.fs.map(ino, at, end.next_multiple_of(ss) - at, true, &mut seg)?;
            assert!(n > 0);
            for s in &seg[..n] {
                let dev = s.dev.unwrap();
                let mut b = vec![0u8; s.len as usize];
                self.dev.read_at(dev, &mut b)?;
                for (i, x) in b.iter_mut().enumerate() {
                    let p = at + i as u64;
                    if p >= off && p < end {
                        *x = data[(p - off) as usize];
                    }
                }
                self.dev.write_at(dev, &b)?;
                at += s.len;
            }
        }
        self.fs.wrote(ino, end);
        Ok(())
    }
    pub fn read(&mut self, ino: u64) -> Result<Vec<u8>> {
        let size = self.fs.size(ino)?;
        let mut out = vec![0x55u8; size as usize];
        let mut at = 0u64;
        while at < size {
            let mut seg = [Seg::default(); 4];
            let n = self.fs.map(ino, at, size - at, false, &mut seg)?;
            assert!(n > 0);
            for s in &seg[..n] {
                let o = &mut out[at as usize..(at + s.len) as usize];
                match s.dev {
                    Some(d) => self.dev.0.borrow().img.read_at(d, o)?,
                    None => o.fill(0),
                }
                at += s.len;
            }
        }
        for ((_, pg), p) in self.cache.iter().flat_map(|c| c.range((ino, 0)..=(ino, u64::MAX))) {
            let o = (pg * PAGE) as usize;
            let k = p.len().min(out.len().saturating_sub(o));
            if k > 0 {
                out[o..o + k].copy_from_slice(&p[..k]);
            }
        }
        Ok(out)
    }
    pub fn sync(&mut self) -> Result<()> {
        for i in self.unwritten() {
            while self.write_back(i, 1 << 20)? {}
        }
        let mut at = 0;
        while let Some(i) = self.fs.next_gap(at, true) {
            while self.fs.fill_gap(i, self.fs.size(i)?, 1 << 20)? {}
            at = i;
        }
        self.fs.commit(true)
    }
    pub fn umount(mut self) -> Vec<u8> {
        self.sync().expect("sync");
        self.fs.mark_clean(false).expect("clean");
        self.dev.image()
    }
    /// Everything, as the writer shows it.
    pub fn tree(&mut self) -> Result<Tree> {
        let mut t = Tree::new();
        let mut todo = vec![(fat_core::rw::ROOT, String::new())];
        while let Some((d, p)) = todo.pop() {
            let mut v = Vec::new();
            self.fs.readdir(d, 0, &mut |n, i, is_dir, _| {
                v.push((String::from_utf16(n).unwrap(), i, is_dir));
                true
            })?;
            for (n, i, is_dir) in v {
                let path = format!("{}/{}", p, n);
                let (j, exact) = self.fs.lookup(d, &u(&n))?;
                assert_eq!((i, true), (j, exact), "{}", path);
                if is_dir {
                    t.insert(path.clone(), None);
                    todo.push((i, path));
                } else {
                    let b = self.read(i)?;
                    t.insert(path, Some(b));
                }
            }
        }
        Ok(t)
    }
}

pub fn parse(img: &[u8], exfat: bool) -> Result<Tree> {
    if exfat { tree_of_fs(&ExfatVolume::open(img)?) } else { tree_of_fs(&FatVolume::open(img)?) }
}

pub struct Report {
    /// Clusters marked used that nothing uses.
    pub lost: usize,
    /// Pairs of names for the same clusters.
    pub twice: Vec<(String, String)>,
    pub dirty: bool,
}

/// The tests make no directories this deep.
fn no_loop(path: &str) -> std::result::Result<(), String> {
    if path.matches('/').count() > 24 { Err(format!("a directory loop: {}", path)) } else { Ok(()) }
}

/// Check that no cluster belongs to two files (other than two names for the very same chain) and that every one in use is marked.
pub fn check_image(img: &[u8], exfat: bool) -> std::result::Result<Report, String> {
    let le32 = |o: usize| u32::from_le_bytes(img[o..o + 4].try_into().unwrap());
    let mut owner: HashMap<u32, String> = HashMap::new();
    let mut twice = Vec::new();
    let mut claim = |c: u32, who: &str| -> std::result::Result<(), String> {
        if let Some(o) = owner.insert(c, who.into()) {
            if o == who {
                return Err(format!("cluster {} twice in {}", c, who));
            }
            if !twice.contains(&(o.clone(), who.to_string())) {
                twice.push((o, who.into()));
            }
        }
        Ok(())
    };
    let e = |x: Error| format!("{}", x);
    let (used, dirty): (Vec<bool>, bool);
    if exfat {
        let v = ExfatVolume::open(img).map_err(e)?;
        let g = v.geometry().clone();
        let next = |c: u32| le32(g.fat_off as usize + c as usize * 4);
        let mut bm = 0;
        let mut c = g.root_cluster;
        loop {
            claim(c, "/")?;
            let o = (g.heap_off + (c as u64 - 2) * g.cluster_size) as usize;
            for k in (0..g.cluster_size as usize).step_by(32) {
                let (t, f, l) = (img[o + k], le32(o + k + 20), le32(o + k + 24) as u64);
                if t == 0x81 || t == 0x82 {
                    if t == 0x81 {
                        bm = f;
                    }
                    for i in 0..l.div_ceil(g.cluster_size) as u32 {
                        claim(f + i, if t == 0x81 { "bitmap" } else { "upcase" })?;
                    }
                }
            }
            c = next(c);
            if c == u32::MAX {
                break;
            }
        }
        let mut todo = vec![(v.root(), String::new())];
        while let Some((d, p)) = todo.pop() {
            for x in v.read_dir(&d) {
                let x = x.map_err(e)?;
                let path = format!("{}/{}", p, x.name_lossy());
                let mut c = x.first_cluster;
                let n = x.size.div_ceil(g.cluster_size);
                for i in 0..n {
                    if c < 2 || c - 2 >= g.cluster_count {
                        return Err(format!("{}: cluster {:#x}", path, c));
                    }
                    claim(c, &path)?;
                    if i + 1 < n {
                        c = if x.no_fat_chain { c + 1 } else { next(c) };
                    }
                }
                if !x.no_fat_chain && n > 0 && next(c) != u32::MAX && !(g.flags & 2 != 0) {
                    return Err(format!("{}: chain too long on a clean volume", path));
                }
                if x.is_dir {
                    no_loop(&path)?;
                    todo.push((v.dir_stream(&x).map_err(e)?, path));
                }
            }
        }
        let bo = (g.heap_off + (bm as u64 - 2) * g.cluster_size) as usize;
        used = (0..g.cluster_count as usize).map(|i| img[bo + i / 8] >> (i % 8) & 1 != 0).collect();
        dirty = g.flags & 2 != 0;
    } else {
        let v = FatVolume::open(img).map_err(e)?;
        let g = v.geometry().clone();
        dirty = img[if g.fat_type == FatType::Fat32 { 65 } else { 37 }] & 1 != 0;
        let mut chain = |c0: u32, who: &str| -> std::result::Result<u64, String> {
            let (mut c, mut n) = (c0, 0);
            loop {
                claim(c, who)?;
                n += 1;
                match v.fat_next(c).map_err(e)? {
                    fat_core::stream::Fat::Next(x) => c = x,
                    fat_core::stream::Fat::End => return Ok(n),
                    _ => return Err(format!("{}: the chain runs into a free cluster after {}", who, c)),
                }
            }
        };
        if g.root_cluster != 0 {
            chain(g.root_cluster, "/")?;
        }
        let mut todo = vec![(v.root(), String::new())];
        while let Some((d, p)) = todo.pop() {
            for x in v.read_dir(&d) {
                let x = x.map_err(e)?;
                if x.is_dot() {
                    continue;
                }
                let path = format!("{}/{}", p, x.name_lossy());
                let n = if x.first_cluster == 0 { 0 } else { chain(x.first_cluster, &path)? };
                let need = x.size.div_ceil(g.cluster_bytes());
                if !x.is_dir && (n < need || (n > need && !dirty)) {
                    return Err(format!("{}: {} clusters for {} bytes", path, n, x.size));
                }
                if x.is_dir {
                    no_loop(&path)?;
                    todo.push((v.dir_stream(&x).map_err(e)?, path));
                }
            }
        }
        used = (0..g.cluster_count).map(|i| v.fat_next(i + 2).map_or(true, |f| f != fat_core::stream::Fat::Free)).collect();
        let (a, b) = (g.fat_off as usize, g.fat_bytes() as usize);
        if !dirty && g.num_fats == 2 && img[a..a + b] != img[a + b..a + 2 * b] {
            return Err("the FAT copies differ".into());
        }
        if !dirty && g.fat_type == FatType::Fat32 {
            let f = le32(g.fsinfo_sector.unwrap() as usize * g.bytes_per_sector as usize + 488);
            let real = used.iter().filter(|u| !**u).count() as u32;
            if f != real {
                return Err(format!("FSInfo says {} free, there are {}", f, real));
            }
        }
    }
    for (c, who) in &owner {
        if !used.get(*c as usize - 2).copied().unwrap_or(false) {
            return Err(format!("cluster {} of {} is not marked", c, who));
        }
    }
    let lost = used.iter().filter(|u| **u).count() - owner.len();
    if lost > 0 && !dirty {
        return Err(format!("{} lost clusters on a clean volume", lost));
    }
    Ok(Report { lost, twice, dirty })
}

/// fsck of a volume that must be fine.
pub fn fsck(img: &[u8], exfat: bool, dir: &Path) {
    let p = dir.join("img");
    std::fs::write(&p, img).unwrap();
    let mut c = if exfat {
        if !have("fsck.exfat") {
            return;
        }
        let mut c = Command::new("fsck.exfat");
        c.arg("-n");
        c
    } else {
        if !have("fsck.fat") {
            return;
        }
        let mut c = Command::new("fsck.fat");
        c.args(["-n", "-V", "-v"]);
        c
    };
    let (rc, out) = run_rc(c.arg(&p));
    assert_eq!(rc, 0, "{}", out);
}

/// The image after a power cut: everything up to the last flush before `at`, and some sectors of what followed.
/// A request that begins in `whole` lands as a whole or not at all.
pub fn cut(base: &[u8], log: &[Ev], at: usize, ss: usize, r: &mut Rng, mode: u64, whole: &std::ops::Range<u64>) -> Vec<u8> {
    let mut img = base.to_vec();
    let last = log[..at].iter().rposition(|e| matches!(e, Ev::Flush)).unwrap_or(0);
    for (i, e) in log[..at].iter().enumerate() {
        let Ev::Write(off, d) = e else { continue };
        let unit = if whole.contains(off) { d.len() } else { ss };
        for (k, s) in d.chunks(unit).enumerate() {
            let keep = i < last || match mode {
                0 => true,
                1 => i + 1 < at || k == 0,
                _ => r.below(2) == 0,
            };
            if keep {
                let o = *off as usize + k * unit;
                img[o..o + s.len()].copy_from_slice(s);
            }
        }
    }
    img
}
