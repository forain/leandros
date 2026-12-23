//! Volumes whose checksums are right and whose contents are not: every walk of the reader has to end with an error, after few reads
//! and with little memory. The blocks are made here, no image is needed. Each case has a sound neighbour, so that a block
//! this file builds wrongly cannot pass for a refusal.
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::collections::BTreeMap;

use xfs_core::attr::*;
use xfs_core::btree::*;
use xfs_core::crc::update_cksum;
use xfs_core::dir::*;
use xfs_core::feature::*;
use xfs_core::inode::*;
use xfs_core::read::*;
use xfs_core::sb::{Superblock, SB_CRC_OFF, SB_MAGIC};
use xfs_core::Error;

// ---- memory, per test thread ----

struct Count;
thread_local! {
    static LIVE: Cell<isize> = const { Cell::new(0) };
    static PEAK: Cell<isize> = const { Cell::new(0) };
}
fn count(n: isize) {
    let _ = LIVE.try_with(|l| {
        l.set(l.get() + n);
        let _ = PEAK.try_with(|p| p.set(p.get().max(l.get())));
    });
}
unsafe impl GlobalAlloc for Count {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        count(l.size() as isize);
        unsafe { System.alloc(l) }
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        count(-(l.size() as isize));
        unsafe { System.dealloc(p, l) }
    }
}
#[global_allocator]
static ALLOC: Count = Count;

/// Most bytes `f` held at once.
fn peak<T>(f: impl FnOnce() -> T) -> (T, usize) {
    let l = LIVE.with(|l| l.get());
    PEAK.with(|p| p.set(l));
    let r = f();
    (r, (PEAK.with(|p| p.get()) - l) as usize)
}

// ---- the volume ----

const BS: usize = 4096;
const INO: u64 = 128;
const UUID: [u8; 16] = [7; 16];
const NULL: u64 = u64::MAX;
/// The first file block of a directory's leaf area.
const LEAF: u64 = DIR2_LEAF_OFFSET / BS as u64;

#[derive(Default)]
struct Dev {
    b: BTreeMap<u64, Vec<u8>>,
    reads: Cell<usize>,
}
impl BlockDev for Dev {
    fn read(&self, daddr: u64, buf: &mut [u8]) -> xfs_core::Result<()> {
        self.reads.set(self.reads.get() + 1);
        let b = self.b.get(&(daddr / 8)).ok_or(Error::Io)?;
        let o = (daddr % 8) as usize * 512;
        buf.copy_from_slice(b.get(o..o + buf.len()).ok_or(Error::Io)?);
        Ok(())
    }
}

fn put(b: &mut [u8], o: usize, v: &[u8]) {
    b[o..o + v.len()].copy_from_slice(v);
}
macro_rules! be {
    ($b:expr, $($o:expr => $v:expr),* $(,)?) => { $(put(&mut $b, $o, &$v.to_be_bytes());)* };
}

fn superblock() -> Vec<u8> {
    let mut b = vec![0u8; BS];
    be!(b, 0 => SB_MAGIC, 4 => BS as u32, 8 => 1024u64, 48 => 512u64, 56 => INO, 84 => 1024u32, 88 => 1u32, 96 => 256u32,
        100 => 5u16, 102 => 512u16, 104 => 512u16, 106 => 8u16, 200 => VERSION2_CRCBIT, 216 => INCOMPAT_FTYPE | INCOMPAT_NREXT64);
    put(&mut b, 32, &UUID);
    put(&mut b, 120, &[12, 9, 9, 3, 10]);
    update_cksum(&mut b[..512], SB_CRC_OFF);
    b
}

fn fs(blocks: Vec<(u64, Vec<u8>)>) -> Fs<Dev> {
    let mut d = Dev::default();
    d.b.insert(0, superblock());
    d.b.extend(blocks);
    let f = Fs::open(d).unwrap();
    f.dev().reads.set(0);
    f
}
fn sb() -> Superblock {
    fs(vec![]).sb.clone()
}

/// One fork of the inode: format, extent count, contents.
type Fork<'a> = (u8, u64, &'a [u8]);

/// Inode `INO` of type `ty` with 64-bit extent counters; with an attribute fork the data fork has 168 bytes.
fn try_inode(ty: u16, size: u64, data: Fork, attr: Option<Fork>) -> xfs_core::Result<Inode> {
    let mut b = vec![0u8; 512];
    be!(b, 0 => DINODE_MAGIC, 2 => ty | 0o644, 16 => 1u32, 24 => data.1, 56 => size, 96 => u32::MAX, 120 => DIFLAG2_NREXT64, 152 => INO);
    (b[4], b[5], b[83]) = (3, data.0, FMT_EXTENTS);
    put(&mut b, 160, &UUID);
    put(&mut b, DINODE_CORE_SIZE, data.2);
    if let Some(a) = attr {
        (b[82], b[83]) = (21, a.0);
        be!(b, 76 => a.1 as u32);
        put(&mut b, DINODE_CORE_SIZE + 168, a.2);
    }
    Inode::from_view(&sb(), INO, b)
}
fn inode(ty: u16, size: u64, data: Fork, attr: Option<Fork>) -> Inode {
    try_inode(ty, size, data, attr).unwrap()
}

fn ext(startoff: u64, startblock: u64, blockcount: u32) -> [u8; 16] {
    BmbtRec { startoff, startblock, blockcount, unwritten: false }.pack()
}
/// The root of an extent tree in a fork of `len` bytes.
fn root(len: usize, level: u16, ptrs: &[u64]) -> Vec<u8> {
    let mut b = vec![0u8; len];
    be!(b, 0 => level, 2 => ptrs.len() as u16);
    for (i, p) in ptrs.iter().enumerate() {
        be!(b, 4 + (len - 4) / 16 * 8 + 8 * i => p);
    }
    b
}
fn bmbt(at: u64, level: u16, n: usize, body: impl Fn(&mut Vec<u8>)) -> (u64, Vec<u8>) {
    let mut b = vec![0u8; BS];
    be!(b, 0 => MAGIC_BMBT, 4 => level, 6 => n as u16, 8 => NULL, 16 => NULL, 24 => at * 8, 56 => INO);
    put(&mut b, 40, &UUID);
    body(&mut b);
    update_cksum(&mut b, LBLOCK_CRC_OFF);
    (at, b)
}
fn bmbt_leaf(at: u64, recs: &[[u8; 16]]) -> (u64, Vec<u8>) {
    bmbt(at, 0, recs.len(), |b| recs.iter().enumerate().for_each(|(i, r)| put(b, LBLOCK_HDR_SIZE + 16 * i, r)))
}
fn bmbt_node(at: u64, level: u16, ptrs: &[u64]) -> (u64, Vec<u8>) {
    let half = LBLOCK_HDR_SIZE + (BS - LBLOCK_HDR_SIZE) / 16 * 8;
    bmbt(at, level, ptrs.len(), |b| ptrs.iter().enumerate().for_each(|(i, p)| put(b, half + 8 * i, &p.to_be_bytes())))
}

/// A block of a hash tree with its sibling links (forward, backward).
fn da(at: u64, magic: u16, link: (u32, u32), body: impl Fn(&mut Vec<u8>)) -> (u64, Vec<u8>) {
    let mut b = vec![0u8; BS];
    be!(b, 0 => link.0, 4 => link.1, 8 => magic, 16 => at * 8, 48 => INO);
    put(&mut b, 32, &UUID);
    body(&mut b);
    update_cksum(&mut b, DA3_CRC_OFF);
    (at, b)
}
/// 8-byte entries behind the 64-byte header: node blocks and directory leaves.
fn pairs(at: u64, magic: u16, link: (u32, u32), level: u16, e: &[(u32, u32)]) -> (u64, Vec<u8>) {
    da(at, magic, link, |b| {
        be!(b[..], 56 => e.len() as u16, 58 => level);
        for (i, x) in e.iter().enumerate() {
            be!(b[..], 64 + 8 * i => x.0, 68 + 8 * i => x.1);
        }
    })
}
/// An attribute leaf with one name; `rem`: its value is outside, at (block, length), else it is "v".
fn attr_leaf(at: u64, link: (u32, u32), name: &[u8], rem: Option<(u32, u32)>) -> (u64, Vec<u8>) {
    da(at, ATTR3_LEAF_MAGIC, link, |b| {
        be!(b[..], 56 => 1u16, 60 => 3000u16, 80 => hashname(name), 84 => 3000u16);
        match rem {
            None => {
                b[86] = ATTR_LOCAL;
                be!(b[..], 3000 => 1u16);
                b[3002] = name.len() as u8;
                put(b, 3003, name);
                b[3003 + name.len()] = b'v';
            }
            Some((blk, len)) => {
                be!(b[..], 3000 => blk, 3004 => len);
                b[3008] = name.len() as u8;
                put(b, 3009, name);
            }
        }
    })
}
/// A directory data block with these names.
fn dir_data(at: u64, names: &[&[u8]]) -> (u64, Vec<u8>) {
    let mut b = vec![0u8; BS];
    be!(b, 0 => DIR3_DATA_MAGIC, 8 => at * 8, 40 => INO);
    put(&mut b, 24, &UUID);
    let mut p = DIR3_DATA_HDR_SIZE;
    for n in names {
        let l = data_entsize(n.len(), true);
        be!(b, p => INO, p + l - 2 => p as u16);
        b[p + 8] = n.len() as u8;
        put(&mut b, p + 9, n);
        b[p + 9 + n.len()] = FT_REG_FILE;
        p += l;
    }
    be!(b, p => 0xffffu16, p + 2 => (BS - p) as u16, BS - 2 => p as u16);
    update_cksum(&mut b, DIR3_CRC_OFF);
    (at, b)
}

fn refused<T: std::fmt::Debug>(r: xfs_core::Result<T>) {
    match r {
        Err(Error::BadField(_)) => {}
        r => panic!("{r:?}"),
    }
}

// ---- extent lists and trees ----

#[test]
fn extent_counts_beyond_the_fork() {
    let e = [ext(0, 20, 1), ext(1, 21, 1)].concat();
    let ok = inode(S_IFREG, 8192, (FMT_EXTENTS, 2, &e), None);
    assert_eq!(fs(vec![]).fork_map(&ok, false).unwrap().recs.len(), 2);
    for n in [22, 1 << 28, 1 << 48, 1 << 60, (1 << 60) + 2, u64::MAX] {
        refused(try_inode(S_IFREG, 8192, (FMT_EXTENTS, n, &e), None));
        let mut ip = ok.clone();
        ip.d.nextents = n; // the walk does not rely on the inode check
        refused(fs(vec![]).fork_map(&ip, false));
    }
    refused(try_inode(S_IFREG, 8192, (FMT_BTREE, 1 << 48, &root(336, 1, &[20])), None));
    refused(try_inode(S_IFREG, 1 << 63, (FMT_EXTENTS, 2, &e), None));
    for n in [11, 1 << 28, u32::MAX as u64] {
        refused(try_inode(S_IFREG, 0, (FMT_EXTENTS, 0, &[]), Some((FMT_EXTENTS, n, &e))));
    }
}

#[test]
fn extent_tree_depth() {
    let f = fs(vec![bmbt_leaf(20, &[ext(0, 30, 1)]), bmbt_node(21, 1, &[20])]);
    let ip = |level| inode(S_IFREG, 4096, (FMT_BTREE, 1, &root(336, level, &[21])), None);
    assert_eq!(f.fork_map(&ip(2), false).unwrap().recs.len(), 1);
    f.dev().reads.set(0);
    for level in [5000, u16::MAX] {
        refused(f.fork_map(&ip(level), false));
    }
    assert_eq!(f.dev().reads.get(), 0);
}

#[test]
fn extent_tree_with_repeated_children() {
    let many = |p| vec![p; 250];
    let recs: Vec<_> = (0..250).map(|i| ext(2 * i, 30, 1)).collect();
    // the children one after the other, as they should be
    let f = fs(vec![bmbt_leaf(20, &recs[..100]), bmbt_leaf(21, &recs[100..]), bmbt_node(22, 1, &[20, 21])]);
    let ok = inode(S_IFREG, 4096, (FMT_BTREE, 250, &root(336, 2, &[22])), None);
    assert_eq!(f.fork_map(&ok, false).unwrap().recs.len(), 250);

    for leaf in [bmbt_leaf(20, &recs), bmbt_leaf(20, &[])] {
        let f = fs(vec![leaf, bmbt_node(21, 1, &many(20)), bmbt_node(22, 2, &many(21)), bmbt_node(23, 3, &many(22))]);
        for n in [250, 250u64.pow(4), (1 << 48) - 1] {
            let ip = inode(S_IFREG, 4096, (FMT_BTREE, n, &root(336, 4, &[23])), None);
            f.dev().reads.set(0);
            let (r, mem) = peak(|| f.fork_map(&ip, false));
            refused(r);
            assert!(f.dev().reads.get() < 10 && mem < 1 << 20, "{} reads, {mem} bytes", f.dev().reads.get());
        }
    }
}

#[test]
fn holes_before_far_extents() {
    let f = fs(vec![]);
    let mut b = [1u8; 4096];
    // 2^52 blocks of 4 KiB are 2^64 bytes
    for off in [1 << 51, 1 << 52, (1 << 54) - 1] {
        let ip = inode(S_IFREG, 1 << 40, (FMT_EXTENTS, 1, &ext(off, 20, 1)), None);
        for at in [0, 4095, 5000] {
            b.fill(1);
            assert_eq!(f.read_file(&ip, at, &mut b).unwrap(), 4096);
            assert!(b.iter().all(|&x| x == 0));
        }
    }
    let ip = inode(S_IFREG, i64::MAX as u64, (FMT_EXTENTS, 1, &ext(0, 20, 1)), None);
    assert_eq!(f.read_file(&ip, i64::MAX as u64 - 100, &mut b).unwrap(), 100);
    // an AG number of more than 32 bits
    refused(f.fork_map(&inode(S_IFREG, 4096, (FMT_EXTENTS, 1, &ext(0, (1 << (32 + sb().agblklog)) + 20, 1)), None), false));
    // beyond the offsets an extent can have
    refused(f.fork_map(&inode(S_IFREG, 4096, (FMT_EXTENTS, 1, &ext((1 << 54) - 1, 20, 2)), None), false));
}

// ---- attributes ----

fn with_attrs(n: u64, exts: &[[u8; 16]]) -> Inode {
    inode(S_IFREG, 0, (FMT_EXTENTS, 0, &[]), Some((FMT_EXTENTS, n, &exts.concat())))
}
fn names(f: &Fs<Dev>, ip: &Inode) -> xfs_core::Result<Vec<Vec<u8>>> {
    let mut v = vec![];
    f.attr_names(ip, |n, _| {
        v.push(n.to_vec());
        Ok(())
    })?;
    Ok(v)
}

#[test]
fn attribute_value_lengths() {
    let ip = with_attrs(1, &[ext(0, 20, 2)]);
    let value = |len: usize| {
        let mut b = vec![0u8; BS];
        be!(b, 0 => ATTR_RMT_MAGIC, 8 => len as u32, 32 => INO, 40 => 21u64 * 8);
        put(&mut b, 16, &UUID);
        b[RMT_HDR_SIZE..RMT_HDR_SIZE + len].fill(b'x');
        update_cksum(&mut b, RMT_CRC_OFF);
        (21, b)
    };
    let f = fs(vec![attr_leaf(20, (0, 0), b"big", Some((1, 3000))), value(3000)]);
    assert_eq!(f.attr_get(&ip, 0, b"big").unwrap().unwrap(), vec![b'x'; 3000]);
    assert_eq!(f.attr_list(&ip).unwrap()[0].value.len(), 3000);
    for (len, have) in [(65537, 3000), (u32::MAX, 3000), (2999, 3000), (3000, 0)] {
        let f = fs(vec![attr_leaf(20, (0, 0), b"big", Some((1, len))), value(have)]);
        let (r, mem) = peak(|| f.attr_get(&ip, 0, b"big"));
        refused(r);
        refused(f.attr_list(&ip));
        assert!(mem < 1 << 20, "{mem} bytes");
        // the names do not need the value
        assert_eq!(names(&f, &ip).unwrap(), [b"big"]);
    }
}

#[test]
fn attribute_leaf_links() {
    let ip = with_attrs(1, &[ext(0, 20, 3)]);
    let (ha, hb) = (hashname(b"a"), hashname(b"b"));
    assert!(ha < hb);
    let vol = |l1: (u32, u32), l2: (u32, u32), second: &[u8]| {
        fs(vec![pairs(20, DA3_NODE_MAGIC, (0, 0), 1, &[(ha, 1), (hb, 2)]), attr_leaf(21, l1, b"a", None), attr_leaf(22, l2, second, None)])
    };
    let f = vol((2, 0), (0, 1), b"b");
    assert_eq!(names(&f, &ip).unwrap(), [b"a", b"b"]);
    assert_eq!(f.attr_get(&ip, 0, b"b").unwrap().unwrap(), b"v");
    // a leaf that follows itself, two that follow each other, one that does not know its neighbour
    for (l1, l2) in [((1, 0), (0, 1)), ((1, 1), (0, 1)), ((2, 2), (1, 1)), ((2, 0), (2, 1)), ((2, 0), (0, 7))] {
        let f = vol(l1, l2, b"b");
        let (r, mem) = peak(|| names(&f, &ip));
        refused(r);
        refused(f.attr_list(&ip));
        assert!(f.dev().reads.get() < 20 && mem < 1 << 20);
    }
    // a lookup goes on while the last hash of a leaf is the one it looks for: a ring of leaves with one hash
    let user = |f: &Fs<Dev>| f.attr_get(&ip, ATTR_ROOT, b"a");
    assert_eq!(user(&vol((2, 0), (0, 1), b"a")).unwrap(), None);
    let f = vol((2, 2), (1, 1), b"a");
    refused(user(&f));
    assert!(f.dev().reads.get() < 10);
}

// ---- directories ----

#[test]
fn directory_leaf_links() {
    let h = hashname(b"name");
    let e = [ext(0, 20, 1), ext(LEAF, 21, 3)].concat();
    let ip = inode(S_IFDIR, 4096, (FMT_EXTENTS, 2, &e), None);
    let leaf = |at, link, a| pairs(at, DIR3_LEAFN_MAGIC, link, 0, &[(h, a)]);
    let (l1, l2) = (LEAF as u32 + 1, LEAF as u32 + 2);
    let vol = |k1, k2, last| {
        let root = pairs(21, DA3_NODE_MAGIC, (0, 0), 1, &[(h, l1), (h, l2)]);
        fs(vec![dir_data(20, &[b"name"]), root, leaf(22, k1, 0), leaf(23, k2, last)])
    };
    let entry = DIR3_DATA_HDR_SIZE as u32 / 8;
    assert_eq!(vol((l2, 0), (0, l1), entry).lookup(&ip, b"name").unwrap().unwrap().ino, INO);
    for (k1, k2) in [((l1, l1), (0, l1)), ((l2, l2), (l1, l1)), ((l2, 0), (l2, l1))] {
        let f = vol(k1, k2, 0);
        refused(f.lookup(&ip, b"name"));
        assert!(f.dev().reads.get() < 20);
    }
}

#[test]
fn directory_with_one_block_many_times() {
    // 10,000 file blocks in 40 extent blocks
    let tree = |block: &dyn Fn(u64) -> u64| {
        let mut v: Vec<_> = (0..40).map(|l| bmbt_leaf(100 + l, &(250 * l..250 * l + 250).map(|i| ext(i, block(i), 1)).collect::<Vec<_>>())).collect();
        v.push(bmbt_node(99, 1, &(100..140).collect::<Vec<_>>()));
        v
    };
    let names: Vec<Vec<u8>> = (0..150).map(|i| format!("name-{i:03}").into_bytes()).collect();
    let names: Vec<&[u8]> = names.iter().map(|n| &n[..]).collect();
    let ip = inode(S_IFDIR, 10_000 * 4096, (FMT_BTREE, 10_000, &root(336, 2, &[99])), None);
    let mut v = tree(&|_| 20);
    v.push(dir_data(20, &names));
    let f = fs(v);
    assert_eq!(f.fork_map(&ip, false).unwrap().recs.len(), 10_000);
    let (r, mem) = peak(|| f.readdir(&ip));
    refused(r);
    assert!(f.dev().reads.get() < 200 && mem < 4 << 20, "{} reads, {mem} bytes", f.dev().reads.get());
}

#[test]
fn directory_in_pieces() {
    let names: Vec<Vec<u8>> = (0..90).map(|i| format!("n{i}").into_bytes()).collect();
    let part = |r: std::ops::Range<usize>| names[r].iter().map(|n| &n[..]).collect::<Vec<_>>();
    let leaf = pairs(23, DIR3_LEAFN_MAGIC, (0, 0), 0, &[]);
    let f = fs(vec![dir_data(20, &part(0..40)), dir_data(21, &part(40..41)), dir_data(22, &part(41..90)), leaf]);
    // a hole between the blocks
    let e = [ext(0, 20, 2), ext(7, 22, 1), ext(LEAF, 23, 1)].concat();
    let ip = inode(S_IFDIR, 8 * 4096, (FMT_EXTENTS, 3, &e), None);
    let m = f.dir_map(&ip).unwrap();
    for room in [1, 2, 7, 40, 41, 1000] {
        let (mut all, mut at) = (vec![], 0);
        loop {
            let old = all.len();
            f.readdir_from(&ip, &m, at, |e, behind| {
                if all.len() - old == room {
                    return false;
                }
                assert!(behind > at);
                at = behind;
                all.push(e.name.to_vec());
                true
            })
            .unwrap();
            if all.len() == old {
                break;
            }
        }
        assert_eq!(all, names, "{room} at a time");
    }
    for at in [1 << 32, 1 << 62, u64::MAX] {
        f.readdir_from(&ip, &m, at, |_, _| panic!("an entry behind the end")).unwrap();
    }
}
