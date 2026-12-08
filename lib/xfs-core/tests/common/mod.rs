//! Test scaffolding: image reader, a tiny extent/dir/attr walker built only on the crate's
//! parsers, and xfs_db (black-box oracle) output parsing.
#![allow(dead_code)]

use std::collections::BTreeMap;
use std::fs::File;
use std::os::unix::fs::FileExt;
use std::path::PathBuf;
use std::process::Command;

use xfs_core::attr::*;
use xfs_core::btree::*;
use xfs_core::dir::*;
use xfs_core::feature::Features;
use xfs_core::inode::*;
use xfs_core::sb::{Superblock, NULLAGBLOCK};

pub struct Img {
    pub path: PathBuf,
    f: File,
    pub sb: Superblock,
    pub feat: Features,
}

/// Image path from `var`, else `$XFS_IMG_DIR/<default>` (default ~/xfsimg), else None (skip).
pub fn img_path(var: &str, default: &str) -> Option<PathBuf> {
    if let Ok(p) = std::env::var(var) {
        return Some(PathBuf::from(p));
    }
    let dir = std::env::var("XFS_IMG_DIR")
        .ok()
        .or_else(|| std::env::var("HOME").ok().map(|h| format!("{h}/xfsimg")))?;
    let p = PathBuf::from(dir).join(default);
    p.exists().then_some(p)
}

impl Img {
    pub fn open_path(path: PathBuf) -> Img {
        let f = File::open(&path).expect("open image");
        let mut b = vec![0u8; 4096];
        f.read_exact_at(&mut b, 0).unwrap();
        let (sb, feat) = Superblock::open(&b).expect("superblock");
        Img { path, f, sb, feat }
    }
    pub fn open(var: &str, default: &str) -> Option<Img> {
        match img_path(var, default) {
            Some(p) => Some(Img::open_path(p)),
            None => {
                eprintln!("SKIP: no image ({var} / {default}); run tests/xfs/fmt-test.sh");
                None
            }
        }
    }
    pub fn read(&self, off: u64, len: usize) -> Vec<u8> {
        let mut b = vec![0u8; len];
        self.f.read_exact_at(&mut b, off).expect("read image");
        b
    }
    pub fn read_ag_sector(&self, agno: u32, sector: u32) -> Vec<u8> {
        self.read(self.sb.ag_sector_byte(agno, sector), self.sb.sectsize as usize)
    }
    pub fn read_agb(&self, agno: u32, agbno: u32, nblk: u32) -> Vec<u8> {
        self.read(self.sb.agb_byte(agno, agbno), (nblk * self.sb.blocksize) as usize)
    }
    pub fn read_fsb(&self, fsb: u64, nblk: u32) -> Vec<u8> {
        self.read(self.sb.fsb_daddr(fsb) << 9, (nblk * self.sb.blocksize) as usize)
    }
    pub fn inode_raw(&self, ino: u64) -> Vec<u8> {
        let (ag, bno, off) = inode_location(&self.sb, ino);
        self.read(self.sb.agb_byte(ag, bno) + off as u64, self.sb.inodesize as usize)
    }
    pub fn inode(&self, ino: u64) -> (Dinode, Vec<u8>) {
        let raw = self.inode_raw(ino);
        let d = Dinode::parse(&self.sb, ino, &raw).unwrap_or_else(|e| panic!("inode {ino}: {e:?}"));
        (d, raw)
    }

    // ---- per-AG tree walks ----

    /// All blocks of a per-AG tree (breadth first from the root), each fully verified.
    pub fn walk_tree(&self, kind: BtKind, agno: u32, root: u32, level: u32) -> Vec<(u32, Vec<u8>)> {
        let mut out = vec![];
        let mut cur = vec![root];
        for lvl in (0..level).rev() {
            let mut next = vec![];
            let mut prev: Option<u32> = None;
            let mut seen_in_level = vec![];
            for &bno in &cur {
                let buf = self.read_agb(agno, bno, 1);
                let b = SBlock::parse(&self.sb, kind, agno, bno, &buf).unwrap_or_else(|e| panic!("{kind:?} ag{agno} blk{bno}: {e:?}"));
                assert_eq!(b.hdr.level as u32, lvl, "{kind:?} level");
                if let Some(p) = prev {
                    assert_eq!(b.hdr.leftsib, p, "left sibling chain");
                } else {
                    assert_eq!(b.hdr.leftsib, NULLAGBLOCK);
                }
                prev = Some(bno);
                seen_in_level.push(bno);
                if !b.is_leaf() {
                    for i in 0..b.numrecs() {
                        next.push(b.node_ptr(i));
                    }
                }
                out.push((bno, buf));
            }
            // last block of the level has no right sibling
            let last = out.last().unwrap();
            let lb = SBlock::parse(&self.sb, kind, agno, last.0, &last.1).unwrap();
            assert_eq!(lb.hdr.rightsib, NULLAGBLOCK);
            cur = next;
        }
        out
    }

    // ---- inode forks ----

    /// Extent map of the data or attribute fork (walks the bmbt for btree format).
    pub fn extents(&self, ino: u64, d: &Dinode, raw: &[u8], attr: bool) -> (Vec<BmbtRec>, u64) {
        let (fmt, n, fork) = if attr {
            (d.aformat, d.anextents as u64, d.attr_fork(&self.sb, raw))
        } else {
            (d.format, d.nextents, d.data_fork(&self.sb, raw))
        };
        match fmt {
            FMT_EXTENTS => (extent_list(fork, n as usize).collect(), 0),
            FMT_BTREE => {
                let root = BmdrRoot::parse(fork).unwrap();
                let mut recs = vec![];
                let mut nblocks = 0u64;
                let mut cur: Vec<u64> = (0..root.numrecs as usize).map(|i| root.ptr(i)).collect();
                for _ in 0..root.level {
                    let mut next = vec![];
                    for &fsb in &cur {
                        let buf = self.read_fsb(fsb, 1);
                        let b = BmbtBlock::parse(&self.sb, self.sb.fsb_daddr(fsb), ino, &buf).unwrap();
                        nblocks += 1;
                        if b.is_leaf() {
                            for i in 0..b.numrecs() {
                                recs.push(b.rec(i));
                            }
                        } else {
                            for i in 0..b.numrecs() {
                                next.push(b.node_ptr(i));
                            }
                        }
                    }
                    cur = next;
                }
                (recs, nblocks)
            }
            _ => (vec![], 0),
        }
    }

    /// Read `nblk` blocks at logical block `lblk` of a fork (must be fully mapped, contiguous).
    pub fn read_logical(&self, ext: &[BmbtRec], lblk: u64, nblk: u32) -> Option<(u64, Vec<u8>)> {
        let e = ext.iter().find(|e| e.startoff <= lblk && lblk < e.startoff + e.blockcount as u64)?;
        let fsb = e.startblock + (lblk - e.startoff);
        assert!(lblk + nblk as u64 <= e.startoff + e.blockcount as u64, "multi-extent read");
        Some((self.sb.fsb_daddr(fsb), self.read_fsb(fsb, nblk)))
    }

    // ---- directories ----

    /// Entries (excluding "." and "..") of a directory, with deep verification of leaf/free/node
    /// blocks against the data blocks. Returns (name, ino, ftype).
    pub fn read_dir(&self, ino: u64, d: &Dinode, raw: &[u8]) -> Vec<(Vec<u8>, u64, u8)> {
        let ftype = self.feat.ftype;
        let mut out = vec![];
        if d.format == FMT_LOCAL {
            let sf = SfDir::parse(d.data_fork(&self.sb, raw), d.size, ftype).unwrap();
            for e in sf.iter() {
                let e = e.unwrap();
                out.push((e.name.to_vec(), e.ino, e.ftype));
            }
            return out;
        }
        let (ext, _) = self.extents(ino, d, raw, false);
        let dblk = 1u32 << self.sb.dirblklog;
        let bs = self.sb.blocksize as u64;
        let leaf_start = DIR2_LEAF_OFFSET / bs;
        let free_start = DIR2_FREE_OFFSET / bs;
        let mut data_blocks: BTreeMap<u64, Vec<u8>> = BTreeMap::new(); // dir block idx -> bytes
        let mut entries_at: BTreeMap<u64, (u32, Vec<u8>)> = BTreeMap::new(); // byte pos -> (hash,name)
        let mut leafs = vec![];
        let mut frees = vec![];
        for e in &ext {
            let mut l = e.startoff;
            while l < e.startoff + e.blockcount as u64 {
                let (daddr, buf) = self.read_logical(&ext, l, dblk).unwrap();
                if l < leaf_start {
                    let idx = l / dblk as u64;
                    let b = DataBlock::parse(&self.sb, ftype, daddr, ino, &buf).unwrap();
                    for it in b.items() {
                        if let DataItem::Entry(en) = it.unwrap() {
                            let pos = idx * self.sb.dirblksize() as u64 + en.offset as u64;
                            entries_at.insert(pos, (hashname(en.name), en.name.to_vec()));
                            if en.name != b"." && en.name != b".." {
                                out.push((en.name.to_vec(), en.ino, en.ftype));
                            }
                        }
                    }
                    if b.is_block_dir() {
                        assert_eq!(idx, 0);
                        assert_eq!(b.hdr.magic, DIR3_BLOCK_MAGIC);
                        let mut live = 0;
                        for i in 0..b.leaf_count as usize {
                            let (h, addr) = b.leaf_entry(i);
                            if addr == 0 {
                                continue; // stale
                            }
                            live += 1;
                            let (eh, name) = entries_at.get(&(addr as u64 * 8)).expect("leaf addr -> entry");
                            assert_eq!(*eh, h, "block dir leaf hash for {:?}", String::from_utf8_lossy(name));
                        }
                        assert_eq!(live + b.leaf_stale as usize, b.leaf_count as usize);
                    }
                    data_blocks.insert(idx, buf);
                } else if l < free_start {
                    leafs.push((daddr, buf));
                } else {
                    frees.push((daddr, buf));
                }
                l += dblk as u64;
            }
        }
        let bs_ = self.sb.blocksize as usize;
        for (daddr, buf) in &leafs {
            let magic = be16(&buf[..bs_], 8);
            if magic == DA3_NODE_MAGIC {
                let n = DaNode::parse(&self.sb, *daddr, ino, buf).unwrap();
                let mut prev = 0;
                for i in 0..n.count as usize {
                    let (h, _) = n.entry(i);
                    assert!(h >= prev);
                    prev = h;
                }
            } else {
                let lf = DirLeaf::parse(&self.sb, *daddr, ino, buf).unwrap();
                let mut prev = 0;
                for i in 0..lf.count as usize {
                    let (h, addr) = lf.entry(i);
                    assert!(h >= prev, "leaf hash order");
                    prev = h;
                    if addr == 0 {
                        continue;
                    }
                    let (eh, name) = entries_at.get(&(addr as u64 * 8)).expect("leaf addr -> entry");
                    assert_eq!(*eh, h, "leaf hash for {:?}", String::from_utf8_lossy(name));
                }
                if lf.info.magic == DIR3_LEAF1_MAGIC {
                    for i in 0..lf.bestcount() as usize {
                        let best = lf.best(i);
                        match data_blocks.get(&(i as u64)) {
                            Some(db) => assert_eq!(best, be16(db, 50), "leaf1 best[{i}]"),
                            None => assert_eq!(best, 0xffff),
                        }
                    }
                }
            }
        }
        for (daddr, buf) in &frees {
            let f = FreeBlock::parse(&self.sb, *daddr, ino, buf).unwrap();
            for i in 0..f.nvalid as usize {
                let idx = f.firstdb as u64 + i as u64;
                match data_blocks.get(&idx) {
                    Some(db) => assert_eq!(f.best(i), be16(db, 50), "free best[{idx}]"),
                    None => assert_eq!(f.best(i), 0xffff),
                }
            }
        }
        out
    }

    // ---- attributes ----

    /// (name, value, flags) of every attribute, remote values resolved and verified.
    pub fn read_attrs(&self, ino: u64, d: &Dinode, raw: &[u8]) -> Vec<(Vec<u8>, Vec<u8>, u8)> {
        let mut out = vec![];
        if !d.has_attr_fork() {
            return out;
        }
        if d.aformat == FMT_LOCAL {
            let sf = SfAttrs::parse(d.attr_fork(&self.sb, raw)).unwrap();
            for a in sf.iter() {
                let a = a.unwrap();
                out.push((a.name.to_vec(), a.value.to_vec(), a.flags));
            }
            return out;
        }
        let (ext, _) = self.extents(ino, d, raw, true);
        let bs = self.sb.blocksize as usize;
        let mut remotes = vec![];
        let mut sorted = ext.clone();
        sorted.sort_by_key(|e| e.startoff);
        for e in &sorted {
            for l in e.startoff..e.startoff + e.blockcount as u64 {
                let (daddr, buf) = self.read_logical(&ext, l, 1).unwrap();
                match be16(&buf, 8) {
                    ATTR3_LEAF_MAGIC => {
                        let lf = AttrLeaf::parse(&self.sb, daddr, ino, &buf).unwrap();
                        let mut prev = 0;
                        for i in 0..lf.count as usize {
                            let (h, a) = lf.entry(i).unwrap();
                            assert!(h >= prev, "attr hash order");
                            prev = h;
                            let want = if a.is_parent() {
                                let p = ParentRec::parse(a.value).unwrap();
                                parent_hash(a.name, p.ino)
                            } else {
                                hashname(a.name)
                            };
                            assert_eq!(h, want, "attr hash {:?}", String::from_utf8_lossy(a.name));
                            if let Some(r) = a.remote {
                                remotes.push((out.len(), r));
                            }
                            out.push((a.name.to_vec(), a.value.to_vec(), a.flags));
                        }
                    }
                    DA3_NODE_MAGIC => {
                        DaNode::parse(&self.sb, daddr, ino, &buf).unwrap();
                    }
                    _ => {} // remote value block, checked below
                }
                let _ = bs;
            }
        }
        for (idx, (valueblk, valuelen)) in remotes {
            let mut val = vec![];
            let mut l = valueblk as u64;
            while (val.len() as u32) < valuelen {
                let (daddr, buf) = self.read_logical(&ext, l, 1).unwrap();
                let h = RmtHdr::parse(&self.sb, ATTR_RMT_MAGIC, daddr, ino, &buf).unwrap();
                assert_eq!(h.offset as usize, val.len());
                val.extend_from_slice(h.payload(&buf));
                l += 1;
            }
            assert_eq!(val.len() as u32, valuelen);
            out[idx].1 = val;
        }
        out
    }

    pub fn read_symlink(&self, ino: u64, d: &Dinode, raw: &[u8]) -> Vec<u8> {
        if d.format == FMT_LOCAL {
            return d.data_fork(&self.sb, raw)[..d.size as usize].to_vec();
        }
        let (ext, _) = self.extents(ino, d, raw, false);
        let mut v = vec![];
        let mut sorted = ext.clone();
        sorted.sort_by_key(|e| e.startoff);
        for e in &sorted {
            for l in e.startoff..e.startoff + e.blockcount as u64 {
                let (daddr, buf) = self.read_logical(&ext, l, 1).unwrap();
                let h = RmtHdr::parse(&self.sb, SYMLINK_RMT_MAGIC, daddr, ino, &buf).unwrap();
                assert_eq!(h.offset as usize, v.len());
                v.extend_from_slice(h.payload(&buf));
            }
        }
        v
    }
}

fn be16(b: &[u8], o: usize) -> u16 {
    u16::from_be_bytes([b[o], b[o + 1]])
}

// ---------------- xfs_db oracle ----------------

/// Run xfs_db read-only with the given commands (TZ=UTC so times are comparable).
pub fn xfs_db(img: &std::path::Path, cmds: &[String]) -> String {
    let mut c = Command::new("xfs_db");
    c.env("TZ", "UTC").arg("-r");
    for x in cmds {
        c.arg("-c").arg(x);
    }
    c.arg(img);
    let o = c.output().expect("run xfs_db (is xfsprogs installed?)");
    assert!(o.status.success(), "xfs_db failed: {}", String::from_utf8_lossy(&o.stderr));
    String::from_utf8_lossy(&o.stdout).into_owned()
}

/// Parse `key = value` lines; continuation lines are appended to the previous value.
pub fn parse_db(out: &str) -> Vec<(String, String)> {
    let mut v: Vec<(String, String)> = vec![];
    for line in out.lines() {
        let is_field = line
            .split_once(" = ")
            .map(|(k, _)| !k.is_empty() && !k.contains(' ') && !k.starts_with(|c: char| c.is_ascii_digit()))
            .unwrap_or(false);
        if is_field {
            let (k, val) = line.split_once(" = ").unwrap();
            v.push((k.to_string(), val.to_string()));
        } else if let Some(last) = v.last_mut() {
            last.1.push(' ');
            last.1.push_str(line.trim());
        }
    }
    v
}

pub fn db_map(out: &str) -> BTreeMap<String, String> {
    parse_db(out).into_iter().collect()
}

pub fn fmt_uuid(u: &[u8; 16]) -> String {
    let h: String = u.iter().map(|b| format!("{b:02x}")).collect();
    format!("{}-{}-{}-{}-{}", &h[0..8], &h[8..12], &h[12..16], &h[16..20], &h[20..32])
}

pub fn null64(v: u64) -> String {
    if v == u64::MAX { "null".into() } else { v.to_string() }
}
pub fn null32(v: u32) -> String {
    if v == u32::MAX { "null".into() } else { v.to_string() }
}

/// `date`-style "Sun Dec  6 15:05:08 2026" in UTC, as xfs_db prints core.*time.sec.
pub fn fmt_ctime(sec: i64) -> String {
    let days = sec.div_euclid(86400);
    let rem = sec.rem_euclid(86400);
    // civil from days (proleptic Gregorian), days since 1970-01-01
    let z = days + 719468;
    let era = z.div_euclid(146097);
    let doe = z.rem_euclid(146097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    let wd = ["Thu", "Fri", "Sat", "Sun", "Mon", "Tue", "Wed"][days.rem_euclid(7) as usize];
    let mon = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"][(m - 1) as usize];
    format!("{wd} {mon} {d:2} {:02}:{:02}:{:02} {y}", rem / 3600, rem % 3600 / 60, rem % 60)
}

/// Parse an xfs_db number: "0x1f" hex or plain decimal.
pub fn num(s: &str) -> u64 {
    match s.strip_prefix("0x") {
        Some(h) => u64::from_str_radix(h, 16).unwrap(),
        None => s.parse().unwrap_or_else(|_| panic!("not a number: {s}")),
    }
}

/// All live inodes of the image (via the inode btrees): (ino, parsed core, raw bytes).
pub fn live_inodes(i: &Img) -> Vec<(u64, Dinode, Vec<u8>)> {
    use xfs_core::ag::Agi;
    let mut v = vec![];
    for ag in 0..i.sb.agcount {
        let agi = Agi::parse(&i.sb, ag, &i.read_ag_sector(ag, 2)).unwrap();
        for (b, buf) in i.walk_tree(BtKind::Ino, ag, agi.root, agi.level) {
            let s = SBlock::parse(&i.sb, BtKind::Ino, ag, b, &buf).unwrap();
            if !s.is_leaf() { continue; }
            for k in 0..s.numrecs() {
                let r = s.inobt_rec(k);
                for slot in 0..64 {
                    if r.slot_present(slot) && !r.slot_free(slot) {
                        let ino = i.sb.make_ino(ag, r.startino + slot);
                        let (d, raw) = i.inode(ino);
                        v.push((ino, d, raw));
                    }
                }
            }
        }
    }
    v
}
