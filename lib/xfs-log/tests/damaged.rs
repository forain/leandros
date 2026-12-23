//! Inodes whose checksums are right and whose contents are not, as the write side reads them: an error after few reads, no panic.
//! Needs XFS_TEST_IMG (`xs.img`, only read): the root directory's inode is replaced in memory. Each case has a sound neighbour.
use std::cell::Cell;
use std::fs::File;

use xfs_core::attr::*;
use xfs_core::btree::*;
use xfs_core::crc::update_cksum;
use xfs_core::dir::*;
use xfs_core::feature::*;
use xfs_core::inode::*;
use xfs_core::sb::Superblock;
use xfs_core::allocfmt::Tree;
use xfs_log::space::Alloc;
use xfs_log::*;

mod common;
use common::nsmodel::open_sb;
use common::sim::SimDev;

/// Counts the reads.
struct Dev(SimDev, Cell<usize>);
impl BlockDev for Dev {
    fn read(&self, daddr: u64, buf: &mut [u8]) -> Result<()> {
        self.1.set(self.1.get() + 1);
        self.0.read(daddr, buf)
    }
}
impl LogDev for Dev {
    fn write(&mut self, daddr: u64, buf: &[u8], preflush: bool, fua: bool) -> Result<()> {
        self.0.write(daddr, buf, preflush, fua)
    }
    fn flush(&mut self) -> Result<()> {
        self.0.flush()
    }
}

struct Vol {
    path: String,
    sb: Superblock,
    /// The first of a few blocks to use (an address in the last AG; nothing here allocates).
    free: u64,
}

fn vol() -> Option<Vol> {
    let Ok(path) = std::env::var("XFS_TEST_IMG") else {
        eprintln!("SKIP: XFS_TEST_IMG not set (tests/xfs/xfstrans-test.sh)");
        return None;
    };
    let mut sb = open_sb(&File::open(&path).unwrap());
    // the writer does not take directories with parent pointers
    sb.features_incompat &= !INCOMPAT_PARENT;
    sb.features2 &= !VERSION2_PARENTBIT;
    let free = ((sb.agcount as u64 - 1) << sb.agblklog) + sb.ag_blocks(sb.agcount - 1) as u64 / 2;
    Some(Vol { path, sb, free })
}

type Block = (u64, Vec<u8>);

impl Vol {
    /// The root inode with these contents and, besides, `blocks`.
    fn open(&self, edit: impl Fn(&mut [u8]), blocks: &[Block]) -> XLog<Dev> {
        let mut dev = SimDev::new(File::open(&self.path).unwrap());
        let (ag, bno, off) = inode_location(&self.sb, self.sb.rootino);
        let at = self.sb.agb_daddr(ag, bno) + off as u64 / 512;
        let mut ip = vec![0u8; self.sb.inodesize as usize];
        dev.read(at, &mut ip).unwrap();
        ip[DINODE_CORE_SIZE..].fill(0);
        ip[82] = 0;
        let flags2 = be64(&ip, 120) | DIFLAG2_NREXT64;
        put(&mut ip, 120, &flags2.to_be_bytes());
        edit(&mut ip);
        update_cksum(&mut ip, DINODE_CRC_OFF);
        for (d, b) in std::iter::once((at, &ip)).chain(blocks.iter().map(|(f, b)| (self.sb.fsb_daddr(*f), b))) {
            for (i, s) in b.chunks(512).enumerate() {
                dev.ov.insert(d + i as u64, s.try_into().unwrap());
            }
        }
        XLog::open(Dev(dev, Cell::new(0)), self.sb.clone()).unwrap()
    }
    fn bmbt(&self, at: u64, level: u16, n: usize, body: impl Fn(&mut [u8])) -> Block {
        let mut b = vec![0u8; self.sb.blocksize as usize];
        put(&mut b, 0, &MAGIC_BMBT.to_be_bytes());
        put(&mut b, 4, &level.to_be_bytes());
        put(&mut b, 6, &(n as u16).to_be_bytes());
        b[8..24].fill(0xff);
        put(&mut b, 24, &self.sb.fsb_daddr(at).to_be_bytes());
        put(&mut b, 40, &self.sb.block_uuid());
        put(&mut b, 56, &self.sb.rootino.to_be_bytes());
        body(&mut b);
        update_cksum(&mut b, LBLOCK_CRC_OFF);
        (at, b)
    }
    fn leaf(&self, at: u64, recs: &[[u8; 16]]) -> Block {
        self.bmbt(at, 0, recs.len(), |b| recs.iter().enumerate().for_each(|(i, r)| put(b, LBLOCK_HDR_SIZE + 16 * i, r)))
    }
    fn node(&self, at: u64, level: u16, ptrs: &[u64]) -> Block {
        let half = LBLOCK_HDR_SIZE + (self.sb.blocksize as usize - LBLOCK_HDR_SIZE) / 16 * 8;
        self.bmbt(at, level, ptrs.len(), |b| ptrs.iter().enumerate().for_each(|(i, p)| put(b, half + 8 * i, &p.to_be_bytes())))
    }
}

fn be64(b: &[u8], o: usize) -> u64 {
    xfs_core::util::be64(b, o)
}
fn put(b: &mut [u8], o: usize, v: &[u8]) {
    b[o..o + v.len()].copy_from_slice(v);
}
fn ext(startoff: u64, startblock: u64, blockcount: u32) -> [u8; 16] {
    BmbtRec { startoff, startblock, blockcount, unwritten: false }.pack()
}
/// A data fork: format, extent count, contents.
fn data(ip: &mut [u8], ty: u16, fmt: u8, n: u64, fork: &[u8]) {
    put(ip, 2, &(ty | 0o755).to_be_bytes());
    ip[5] = fmt;
    put(ip, 24, &n.to_be_bytes());
    put(ip, DINODE_CORE_SIZE, fork);
}
/// The root of an extent tree with one child, for a fork of `len` bytes.
fn root(len: usize, level: u16, child: u64) -> Vec<u8> {
    let mut b = vec![0u8; len];
    put(&mut b, 0, &level.to_be_bytes());
    put(&mut b, 2, &1u16.to_be_bytes());
    put(&mut b, 4 + (len - 4) / 16 * 8, &child.to_be_bytes());
    b
}
fn refused<T: std::fmt::Debug>(r: Result<T>) {
    match r {
        Err(LogError::Corrupt(_)) | Err(LogError::Core(xfs_core::Error::BadField(_))) => {}
        r => panic!("{r:?}"),
    }
}

#[test]
fn extent_trees() {
    let Some(v) = vol() else { return };
    let (f, room) = (v.free, v.sb.inodesize as usize - DINODE_CORE_SIZE);
    let recs: Vec<_> = (0..50).map(|i| ext(2 * i, f + 10, 1)).collect();
    let load = |n: u64, level: u16, blocks: &[Block]| {
        let xl = v.open(|ip| data(ip, S_IFREG, FMT_BTREE, n, &root(room, level, f + level as u64 - 1)), blocks);
        xl.dev.1.set(0);
        let r = load_ro(&xl, v.sb.rootino).map(|(k, _)| k.exts.len());
        (r, xl.dev.1.get())
    };
    let good = [v.leaf(f, &recs[..20]), v.leaf(f + 5, &recs[20..]), v.node(f + 1, 1, &[f, f + 5])];
    assert_eq!(load(50, 2, &good).0, Ok(50));
    // the same children under block numbers with too large an AG number
    let far = 1u64 << (32 + v.sb.agblklog);
    refused(load(50, 2, &[v.leaf(f, &recs[..20]), v.leaf(f + 5, &recs[20..]), v.node(f + 1, 1, &[f + far, f + 5])]).0);
    refused(load(49, 2, &good).0);
    refused(load(51, 2, &good).0);
    for level in [40, 5000, u16::MAX] {
        refused(load(50, level, &good).0);
    }
    for leaf in [v.leaf(f, &recs), v.leaf(f, &[])] {
        let t = [leaf, v.node(f + 1, 1, &[f; 50]), v.node(f + 2, 2, &[f + 1; 50]), v.node(f + 3, 3, &[f + 2; 50])];
        for n in [50, 50u64.pow(4), (1 << 48) - 1] {
            let (r, reads) = load(n, 4, &t);
            refused(r);
            assert!(reads < 20, "{reads} reads");
        }
    }
}

#[test]
fn attribute_forks() {
    let Some(v) = vol() else { return };
    let f = v.free;
    let bs = v.sb.blocksize as usize;
    // two names; the values of `len` bytes begin at block 1
    let leaf = |len: u32| {
        let mut b = vec![0u8; bs];
        put(&mut b, 8, &ATTR3_LEAF_MAGIC.to_be_bytes());
        put(&mut b, 16, &v.sb.fsb_daddr(f).to_be_bytes());
        put(&mut b, 32, &v.sb.block_uuid());
        put(&mut b, 48, &v.sb.rootino.to_be_bytes());
        put(&mut b, 56, &[0, 2]);
        for (i, name) in [b"a", b"b"].into_iter().enumerate() {
            let at = 500 + 20 * i;
            put(&mut b, 80 + 8 * i, &hashname(name).to_be_bytes());
            put(&mut b, 84 + 8 * i, &(at as u16).to_be_bytes());
            put(&mut b, at, &1u32.to_be_bytes());
            put(&mut b, at + 4, &len.to_be_bytes());
            put(&mut b, at + 8, &[1, name[0]]);
        }
        update_cksum(&mut b, DA3_CRC_OFF);
        (f, b)
    };
    let value = {
        let mut b = vec![0u8; bs];
        put(&mut b, 0, &ATTR_RMT_MAGIC.to_be_bytes());
        put(&mut b, 8, &100u32.to_be_bytes());
        put(&mut b, 16, &v.sb.block_uuid());
        put(&mut b, 32, &v.sb.rootino.to_be_bytes());
        put(&mut b, 40, &v.sb.fsb_daddr(f + 1).to_be_bytes());
        update_cksum(&mut b, RMT_CRC_OFF);
        (f + 1, b)
    };
    let list = |len: u32, e: &[[u8; 16]]| {
        let set = |ip: &mut [u8]| {
            data(ip, S_IFREG, FMT_EXTENTS, 0, &[]);
            (ip[82], ip[83]) = (16, FMT_EXTENTS);
            put(ip, 76, &(e.len() as u32).to_be_bytes());
            put(ip, DINODE_CORE_SIZE + 128, &e.concat());
        };
        let xl = v.open(set, &[leaf(len), value.clone()]);
        attr_list(&xl, v.sb.rootino).map(|l| l.len())
    };
    assert_eq!(list(100, &[ext(0, f, 3)]), Ok(2));
    // more values than the fork has blocks
    refused(list(100, &[ext(0, f, 2)]));
    for len in [65537, u32::MAX] {
        refused(list(len, &[ext(0, f, 3)]));
    }
    // blocks outside the volume, over an AG's headers, over each other
    for e in [ext(0, u64::MAX >> 12, 3), ext(0, (v.sb.agcount as u64) << v.sb.agblklog, 3), ext(0, 0, 3), ext(0, f, 0)] {
        refused(list(100, &[e]));
    }
    refused(list(100, &[ext(0, f, 2), ext(1, f + 1, 2)]));
}

#[test]
fn free_space_outside_the_ag() {
    let Some(v) = vol() else { return };
    let ag = v.sb.agcount - 1;
    let (agf, end) = (v.sb.agb_daddr(ag, 0) + 1, v.sb.ag_blocks(ag));
    let sectors = |d: &mut SimDev, at: u64, n: usize, crc: usize, edit: &dyn Fn(&mut [u8])| {
        let mut b = vec![0u8; n];
        d.read(at, &mut b).unwrap();
        edit(&mut b);
        update_cksum(&mut b, crc);
        for (i, s) in b.chunks(512).enumerate() {
            d.ov.insert(at + i as u64, s.try_into().unwrap());
        }
    };
    let dev = || SimDev::new(File::open(&v.path).unwrap());
    // the free list: longer than needed, every slot holds `blk`
    for blk in [0, end, u32::MAX] {
        let mut d = dev();
        sectors(&mut d, agf, 512, 216, &|b| {
            put(b, 40, &0u32.to_be_bytes());
            put(b, 44, &59u32.to_be_bytes());
            put(b, 48, &60u32.to_be_bytes());
        });
        sectors(&mut d, agf + 2, 512, 32, &|b| (0..60).for_each(|i| put(b, 36 + 4 * i, &blk.to_be_bytes())));
        let mut xl = XLog::open(d, v.sb.clone()).unwrap();
        let mut tp = xl.trans_alloc(1 << 20).unwrap();
        assert_eq!(Alloc::new(&mut xl, &mut tp).agfl_fix(ag), Err(LogError::Corrupt("AGFL block outside the AG")));
    }
    // the first record of the tree by block number
    let d = dev();
    let mut h = [0u8; 512];
    d.read(agf, &mut h).unwrap();
    assert_eq!(h[28..32], [0, 0, 0, 1], "the tree of the last AG is one block");
    let root = v.sb.agb_daddr(ag, u32::from_be_bytes(h[16..20].try_into().unwrap()));
    for (start, len) in [(0, 10), (100, 0), (100, u32::MAX), (end, 1)] {
        let mut d = dev();
        sectors(&mut d, root, v.sb.blocksize as usize, 52, &|b| put(b, 56, &((start as u64) << 32 | len as u64).to_be_bytes()));
        let mut xl = XLog::open(d, v.sb.clone()).unwrap();
        let mut tp = xl.trans_alloc(1 << 20).unwrap();
        refused(Alloc::new(&mut xl, &mut tp).rec_ge(ag, Tree::Bno, &[0; 8]));
    }
}

/// A directory below the node form has no more entries than its one leaf block lists.
#[test]
fn directory_with_too_many_entries() {
    let Some(v) = vol() else { return };
    let mut b = vec![0u8; v.sb.blocksize as usize];
    put(&mut b, 0, &DIR3_DATA_MAGIC.to_be_bytes());
    put(&mut b, 8, &v.sb.fsb_daddr(v.free).to_be_bytes());
    put(&mut b, 24, &v.sb.block_uuid());
    put(&mut b, 40, &v.sb.rootino.to_be_bytes());
    for (i, p) in (64..b.len()).step_by(16).enumerate() {
        // ".", "..", then names of three bytes
        let name: &[u8] = match i { 0 => b".", 1 => b"..", _ => &[b'a' + (i % 26) as u8, b'a' + (i / 26) as u8, b'x'] };
        put(&mut b, p, &(v.sb.rootino + i as u64).to_be_bytes());
        b[p + 8] = name.len() as u8;
        put(&mut b, p + 9, name);
        put(&mut b, p + 14, &(p as u16).to_be_bytes());
    }
    update_cksum(&mut b, 4);
    let load = |n: u64| {
        let e: Vec<u8> = (0..n).flat_map(|i| ext(i, v.free, 1)).collect();
        let xl = v.open(|ip| data(ip, S_IFDIR, FMT_EXTENTS, n, &e), &[(v.free, b.clone())]);
        xl.dev.1.set(0);
        (xfs_log::dir::Dir::load(&xl, v.sb.rootino).map(|_| ()), xl.dev.1.get())
    };
    let (r, reads) = load(15);
    assert_eq!(r, Err(LogError::Corrupt("dir: more entries than the leaf block can list")));
    assert!(reads < 10, "{reads} reads");
    // few enough: refused for another reason
    assert_eq!(load(1).0, Err(LogError::Corrupt("dir: block form without exactly one block-magic block")));
}

#[test]
fn directory_blocks_behind_the_free_index() {
    let Some(v) = vol() else { return };
    let bs = v.sb.blocksize as u64;
    for end in [1 << 40, (1 << 54) - 1] {
        let e = [ext(DIR2_LEAF_OFFSET / bs, v.free, 1), ext(DIR2_FREE_OFFSET / bs, v.free + 1, 1), ext(end, v.free + 2, 1)].concat();
        let xl = v.open(|ip| data(ip, S_IFDIR, FMT_EXTENTS, 3, &e), &[]);
        refused(xfs_log::dir::Dir::load(&xl, v.sb.rootino).map(|_| ()));
    }
}
