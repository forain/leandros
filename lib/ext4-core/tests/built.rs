//! Reads images written by the tests themselves (tests/common), so nothing but cargo is needed.
mod common;
use common::*;
use ext4_core::fs::{Fs, Options};
use ext4_core::sb::Kind;
use ext4_core::{xattr, Error};

fn pat(n: usize, k: u8) -> Vec<u8> { (0..n).map(|i| (i as u32).wrapping_mul(2654435761).to_le_bytes()[3] ^ k).collect() }

#[test]
fn ext2_block_map_all_levels() {
    let mut im = Img::new(1024, 4096, false);
    // blocks behind each level: direct, single, double, triple indirect
    let spots = [0u32, 11, 12, 267, 268, 12 + 256 + 65535, 12 + 256 + 65536, 12 + 256 + 65536 + 70_000];
    let pieces: Vec<_> = spots.iter().enumerate().map(|(i, l)| (*l, pat(1024, i as u8))).collect();
    let size = (spots[7] as u64 + 1) * 1024 - 100;
    im.file(12, size, &pieces);
    im.file(13, 30_000, &[(0, pat(30_000, 9))]); // one run over the direct/indirect border
    im.dir(2, 2, &[(12, 1, "sparse"), (13, 1, "plain")]);
    let img = im.finish();
    let fs = open(&img).unwrap();
    let root = fs.inode(2).unwrap();
    let ip = fs.inode(fs.lookup(&root, b"sparse").unwrap()).unwrap();
    for (l, d) in &pieces {
        let mut b = vec![1u8; 3072];
        let off = (*l as u64 * 1024).saturating_sub(1024);
        let n = fs.read(&ip, off, &mut b).unwrap();
        let at = (*l as u64 * 1024 - off) as usize;
        let have = 1024.min(n - at);
        assert_eq!(&b[at..at + have], &d[..have], "block {l}");
    }
    // the extents of data as SEEK_DATA / SEEK_HOLE show them
    let k = 1024u64;
    assert_eq!(fs.seek(&ip, 5, true), Ok(Some(5)));
    assert_eq!(fs.seek(&ip, 5, false), Ok(Some(k)));
    assert_eq!(fs.seek(&ip, k, true), Ok(Some(11 * k)));
    assert_eq!(fs.seek(&ip, 11 * k, false), Ok(Some(13 * k)));
    assert_eq!(fs.seek(&ip, 300 * k, true), Ok(Some(spots[5] as u64 * k)));
    assert_eq!(fs.seek(&ip, spots[7] as u64 * k, false), Ok(Some(size)));
    let ip = fs.inode(13).unwrap();
    let mut b = vec![0; 40_000];
    assert_eq!(fs.read(&ip, 0, &mut b), Ok(30_000));
    assert_eq!(&b[..30_000], &pat(30_000, 9)[..]);
    assert_eq!(fs.read(&ip, 30_000, &mut b), Ok(0));
    assert_eq!(fs.lookup(&root, b"nothing"), Err(Error::NotFound));
    // 128-byte inodes have second granularity and no creation time
    assert_eq!((ip.mtime.sec, ip.mtime.nsec, ip.crtime.sec), (1_600_000_002, 0, 0));
}

#[test]
fn ext4_extents_checksums_times() {
    for bs in [1024usize, 4096, 65536] {
        let mut im = Img::new(bs, 600, true);
        let pieces: Vec<_> = (0..9u32).map(|i| (i * 3, pat(bs, i as u8))).collect(); // 9 extents: a tree with leaves
        im.file(12, 27 * bs as u64, &pieces);
        let p = im.alloc(4);
        im.write(p, &pat(4 * bs, 77));
        let r = im.extent_root(13, &[(0, 1, p), (1, 32768 + 2, p + 1), (4, 1, p + 3)]); // data, unwritten, hole, data
        im.inode(13, 0o100600, 1, 5 * bs as u64, EXTENTS, &r, &[]);
        im.dir(2, 2, &[(12, 1, "tree"), (13, 1, "unwritten")]);
        let img = im.finish();
        let fs = open(&img).unwrap();
        let ip = fs.inode(12).unwrap();
        let mut b = vec![1; 27 * bs];
        assert_eq!(fs.read(&ip, 0, &mut b), Ok(27 * bs));
        for (i, c) in b.chunks(bs).enumerate() {
            if i % 3 == 0 { assert_eq!(c, &pat(bs, (i / 3) as u8)[..]) } else { assert!(c.iter().all(|x| *x == 0)) }
        }
        assert_eq!((ip.mtime.sec, ip.mtime.nsec), (1_600_000_002 + (1 << 32), 123_456_789));
        let ip = fs.inode(13).unwrap();
        let mut b = vec![1; 5 * bs];
        fs.read(&ip, 0, &mut b).unwrap();
        let whole = pat(4 * bs, 77);
        assert_eq!(&b[..bs], &whole[..bs]);
        assert!(b[bs..4 * bs].iter().all(|x| *x == 0), "an unwritten extent never shows what is on the disk");
        assert_eq!(&b[4 * bs..], &whole[3 * bs..]);
        assert_eq!(fs.seek(&ip, bs as u64, true), Ok(Some(4 * bs as u64)));

        // one flipped bit in any checked structure is found
        let leaf = g32(&img[im.inode_off(12)..], 0x28 + 16);
        let dir = g32(&img[im.inode_off(2)..], 0x28 + 20);
        for (at, want) in [
            (1024 + 0x88, Error::BadCrc("superblock")),
            (im.at((bs == 1024) as u32 + 1) + 0xC, Error::BadCrc("group descriptor")),
            (im.inode_off(12) + 0x10, Error::BadCrc("inode")),
            (im.inode_off(12) + 0x91, Error::BadCrc("inode")),
            (im.at(leaf) + 20, Error::BadCrc("extent block")),
            (im.at(dir) + 33, Error::BadCrc("directory block")),
        ] {
            let mut bad = img.clone();
            bad[at] ^= 4;
            assert_eq!(open(&bad).and_then(|f| walk(&f).map(|_| ())), Err(want), "byte {at}, {bs}");
        }
    }
}

#[test]
fn attributes_and_acl() {
    let mut im = Img::new(1024, 400, true);
    // body: user.a = "hi", access ACL (user::rw- user:1000:r-- mask::r-- group::r-- other::---)
    let acl: Vec<u8> = [&1u32.to_le_bytes()[..], &[1, 0, 6, 0], &[2, 0, 4, 0, 0xE8, 3, 0, 0], &[4, 0, 4, 0], &[0x10, 0, 4, 0], &[0x20, 0, 0, 0]].concat();
    let mut body = vec![0u8; 96];
    p32(&mut body, 0, 0xEA02_0000);
    let mut ent = |o: usize, name: &[u8], index: u8, voff: u16, len: u32| {
        body[o] = name.len() as u8;
        body[o + 1] = index;
        p16(&mut body, o + 2, voff);
        p32(&mut body, o + 8, len);
        body[o + 16..o + 16 + name.len()].copy_from_slice(name);
    };
    ent(4, b"a", 1, 88, 2);
    ent(24, b"", 2, 56, acl.len() as u32);
    body[4 + 88..4 + 90].copy_from_slice(b"hi");
    body[60..60 + acl.len()].copy_from_slice(&acl);
    im.inode(12, 0o100640, 1, 0, 0, &[], &body);
    // the same in a block of its own, plus a broken value offset in a second one
    let blk = im.alloc(1);
    let mut b = vec![0u8; 1024];
    p32(&mut b, 0, 0xEA02_0000);
    p32(&mut b, 8, 1);
    b[32..34].copy_from_slice(&[3, 6]);
    p16(&mut b, 34, 1000);
    p32(&mut b, 40, 4);
    b[48..51].copy_from_slice(b"cap");
    b[1000..1004].copy_from_slice(b"VALU");
    let c = ext4_core::crc::crc32c(ext4_core::crc::crc32c(!0, &UUID), &(blk as u64).to_le_bytes());
    let c = ext4_core::crc::crc32c(c, &b);
    p32(&mut b, 16, c);
    im.write(blk, &b);
    im.inode(13, 0o060660, 1, 0, 0, &[0, 0, 0, 0, 0x34, 0x12, 0x10, 0x00], &[]);
    let o = im.inode_off(13);
    p32(&mut im.b, o + 0x68, blk);
    im.seal_inode(13);
    im.dir(2, 2, &[(12, 1, "a"), (13, 4, "blk")]);
    let img = im.finish();
    let fs = open(&img).unwrap();
    let ip = fs.inode(12).unwrap();
    let x = fs.xattrs(&ip).unwrap();
    assert_eq!(x.len(), 2);
    assert_eq!((x[0].index, &x[0].name[..], fs.xattr_value(&ip, &x[0]).unwrap()), (xattr::USER, &b"a"[..], b"hi".to_vec()));
    let posix = xattr::acl_to_posix(&fs.xattr_value(&ip, &x[1]).unwrap()).unwrap();
    assert_eq!(posix.len(), 4 + 5 * 8);
    assert_eq!(&posix[..20], &[2, 0, 0, 0, 1, 0, 6, 0, 255, 255, 255, 255, 2, 0, 4, 0, 0xE8, 3, 0, 0]);
    assert!(!fs.no_xattrs(&ip) && fs.no_xattrs(&fs.inode(2).unwrap()));
    let ip = fs.inode(13).unwrap();
    assert_eq!(ip.rdev(), (0x012, 0x134));
    let x = fs.xattrs(&ip).unwrap();
    assert_eq!((x[0].index, fs.xattr_value(&ip, &x[0]).unwrap()), (xattr::SECURITY, b"VALU".to_vec()));
    let mut bad = img.clone();
    bad[im.at(blk) + 1001] ^= 1;
    assert_eq!(open(&bad).unwrap().xattrs(&ip).err(), Some(Error::BadCrc("attribute block")));
}

#[test]
fn feature_gate_and_geometry() {
    let mk = |f: &dyn Fn(&mut Img)| { let mut im = Img::new(4096, 64, true); im.dir(2, 2, &[]); f(&mut im); im.finish() };
    assert!(open(&mk(&|_| ())).is_ok());
    for bit in [0x1u32, 0x1000, 0x4_0000, 0x8000_0000] {
        assert_eq!(open(&mk(&|i| i.incompat |= bit)).err(), Some(Error::Incompat(bit)));
    }
    assert!(matches!(open(&mk(&|i| i.incompat |= 8)).err(), Some(Error::Unsupported(_))));
    assert!(matches!(open(&mk(&|i| i.incompat |= 0x2_0000)).err(), Some(Error::Unsupported(_))));
    // an unknown read-only-compatible bit does not stop a reader; it is reported
    assert_eq!(open(&mk(&|i| i.ro |= 0x4000_0000)).unwrap().sb.unknown_ro(), 0x4000_0000);
    let img = mk(&|_| ());
    assert!(matches!(open(&img[..img.len() - 4096]).err(), Some(Error::Corrupt(_))), "larger than the device");
    assert_eq!(open(&vec![0; 1 << 20]).err(), Some(Error::NotExt));
    assert_eq!(open(&[0; 100]).err(), Some(Error::NotExt));
    let as_kind = |img: &[u8], kind| Fs::open(Mem(img.to_vec()), Options { kind, noload: false }).err();
    assert!(matches!(as_kind(&img, Kind::Ext2), Some(Error::Unsupported(_))));
    assert!(matches!(as_kind(&img, Kind::Ext3), Some(Error::Unsupported(_))));
    let mut im = Img::new(1024, 64, false);
    im.dir(2, 2, &[]);
    let img = im.finish();
    assert_eq!(as_kind(&img, Kind::Ext2), None);
    assert!(as_kind(&img, Kind::Ext3).is_some(), "ext3 has a journal");
}

#[test]
fn encrypted_and_reserved_inodes() {
    let mut im = Img::new(1024, 200, true);
    im.incompat |= 0x1_0000;
    im.file(12, 10, &[(0, pat(10, 0))]);
    im.dir(13, 2, &[]);
    for i in [12, 13] {
        let o = im.inode_off(i) + 0x20;
        let f = g32(&im.b, o) | 0x800;
        p32(&mut im.b, o, f);
        im.seal_inode(i);
    }
    im.dir(2, 2, &[(12, 1, "secret"), (13, 2, "sdir"), (8, 1, "journal")]);
    let fs = open(&im.finish()).unwrap();
    let mut b = [0; 10];
    assert_eq!(fs.read(&fs.inode(12).unwrap(), 0, &mut b), Err(Error::NoKey));
    assert_eq!(fs.lookup(&fs.inode(13).unwrap(), b"x"), Err(Error::NoKey));
    assert_eq!(fs.readdir(&fs.inode(13).unwrap(), 0, &mut |_, _, _, _| true), Err(Error::NoKey));
    assert_eq!(fs.inode(8).err(), Some(Error::Stale));
}

/// (journal incompat, compat) of every checksum and tag form.
const FORMS: [(u32, u32); 8] = [(0, 0), (1, 0), (3, 0), (1, 1), (1 | 8, 0), (3 | 8, 0), (1 | 0x10, 0), (3 | 0x10, 0)];

#[test]
fn journal_replay_forms() {
    for (inc, compat) in FORMS {
        // ring of 19 blocks, the log starts at 14: it wraps, and the sequence number wraps too
        let mut im = Img::new(1024, 400, true);
        let magic: Vec<u8> = [&J_MAGIC.to_be_bytes()[..], &pat(1020, 5)].concat();
        im.file(12, 4096, &[(0, pat(4096, 1))]);
        im.dir(2, 2, &[(12, 1, "f")]);
        let home = g32(&im.b[im.inode_off(12)..], 0x28 + 20);
        let mut j = Jnl::new(&mut im, 20, 14, inc, compat);
        let mut recs = vec![Rec::Block(home, &magic), Rec::Block(home + 2, &[7; 1024])];
        j.tx(&mut im, &recs, true);
        let new = pat(1024, 50);
        recs = vec![Rec::Block(home + 1, &[9; 1024]), Rec::Block(home + 1, &new)];
        if inc & 1 != 0 { recs.push(Rec::Revoke(home + 2)); }
        j.tx(&mut im, &recs, true);
        j.tx(&mut im, &[Rec::Block(home + 3, &[8; 1024])], false); // never committed
        let img = im.finish();
        let fs = open(&img).unwrap_or_else(|e| panic!("{inc:#x} {compat}: {e}"));
        assert_eq!(fs.replayed(), (2, if inc & 1 != 0 { 2 } else { 3 }));
        let mut b = vec![0; 4096];
        fs.read(&fs.inode(12).unwrap(), 0, &mut b).unwrap();
        let old = pat(4096, 1);
        assert_eq!(&b[..1024], &magic[..], "escaped block, {inc:#x}");
        assert_eq!(&b[1024..2048], &new[..], "the later copy wins");
        assert_eq!(&b[2048..3072], if inc & 1 != 0 { &old[2048..3072] } else { &[7; 1024][..] }, "a revoked block stays as it is");
        assert_eq!(&b[3072..], &old[3072..], "an uncommitted transaction never happened");
        // reads that start inside a logged block
        let mut c = vec![0; 2000];
        fs.read(&fs.inode(12).unwrap(), 2, &mut c).unwrap();
        assert_eq!(c[..], b[2..2002]);
        // noload: the disk as it lies
        let fs = Fs::open(Mem(img), Options { kind: Kind::Ext4, noload: true }).unwrap();
        fs.read(&fs.inode(12).unwrap(), 0, &mut b).unwrap();
        assert_eq!(b, old);
    }
}

#[test]
fn journal_damage() {
    for (inc, compat) in FORMS {
        let build = || {
            let mut im = Img::new(1024, 400, true);
            im.file(12, 2048, &[(0, pat(2048, 1))]);
            im.dir(2, 2, &[(12, 1, "f")]);
            let home = g32(&im.b[im.inode_off(12)..], 0x28 + 20);
            let mut j = Jnl::new(&mut im, 30, 1, inc, compat);
            let a = j.tx(&mut im, &[Rec::Block(home, &[1; 1024])], true);
            let b = j.tx(&mut im, &[Rec::Block(home, &[2; 1024]), Rec::Block(home + 1, &[3; 1024])], true);
            (im, home, a, b)
        };
        let first = |img: &[u8]| -> Result<(u8, u8, bool), Error> {
            let fs = open(img)?;
            let mut b = vec![0; 2048];
            fs.read(&fs.inode(12)?, 0, &mut b)?;
            Ok((b[5], b[1029], fs.replay_cut()))
        };
        let old = pat(2048, 1)[1029];
        let (mut im, _, a, b) = build();
        let img = im.finish();
        assert_eq!(first(&img), Ok((2, 3, false)));
        let at = |blk: u32, o: usize| blk as usize * 1024 + o;
        let checks = inc & 0x18 != 0;
        // a commit block with a wrong checksum: the transaction did not happen
        if checks || compat != 0 {
            let mut x = img.clone();
            x[at(b[3], 17)] ^= 1;
            assert_eq!(first(&x), Ok((1, old, true)), "{inc:#x}");
        }
        // a missing one: the same, without a complaint
        let mut x = img.clone();
        x[at(b[3], 0)] ^= 1;
        assert_eq!(first(&x), Ok((1, old, false)));
        if checks {
            let mut x = img.clone();
            x[at(b[1], 500)] ^= 1;
            assert_eq!(first(&x), Err(Error::BadCrc("log block of a committed transaction")));
            let mut x = img.clone();
            x[at(a[0], 900)] ^= 1;
            assert_eq!(first(&x), Err(Error::BadCrc("log descriptor of a committed transaction")));
        }
        // a block number outside the device is refused before anything is read from it
        let (mut im, _, ..) = build();
        let mut j = Jnl::new(&mut im, 30, 1, inc, compat);
        j.tx(&mut im, &[Rec::Block(400, &[1; 1024])], true);
        assert_eq!(first(&im.finish()), Err(Error::Corrupt("the log names a block outside the device")));
    }
}

#[test]
fn journal_replays_metadata_and_superblock() {
    let mut im = Img::new(1024, 400, true);
    im.dir(2, 2, &[(12, 1, "old")]);
    im.file(12, 5, &[(0, b"hello".to_vec())]);
    let dir = g32(&im.b[im.inode_off(2)..], 0x28 + 20);
    let block = im.dir_block(2, &[(2, 2, "."), (2, 2, ".."), (12, 1, "new")]);
    let mut j = Jnl::new(&mut im, 30, 1, 0x11, 0);
    // the logged superblock is the one of the running file system: other free counts, still "needs recovery"
    im.compat |= 0x20;
    let sb = im.superblock();
    j.tx(&mut im, &[Rec::Block(dir, &block), Rec::Block(1, &sb)], true);
    im.compat &= !0x20;
    let fs = open(&im.finish()).unwrap();
    assert_eq!(walk(&fs).unwrap().keys().collect::<Vec<_>>(), ["/new"]);
    assert_eq!(fs.sb.compat, 0x24);
}

#[test]
fn journal_fast_commits_and_unknown_features_are_refused() {
    // The journal has 30 blocks, 4 of them for fast commits: the ring ends before block 26, the first fast commit is in block 27.
    let mk_at = |inc: u32, tid: Option<u32>, at: u32| {
        let mut im = Img::new(1024, 400, true);
        im.dir(2, 2, &[]);
        let mut j = Jnl::new(&mut im, 30, 1, inc, 0);
        j.tx(&mut im, &[Rec::Block(390, &[1; 1024])], true);
        if let Some(t) = tid {
            let mut b = vec![0u8; 1024];
            p16(&mut b, 0, 9);
            p16(&mut b, 2, 8);
            p32(&mut b, 8, j.seq.wrapping_add(t));
            im.write(j.start + at, &b);
        }
        open(&im.finish()).err()
    };
    let mk = |inc, tid| mk_at(inc, tid, 27);
    assert_eq!(mk_at(0x31, Some(0), 26), None, "the block between the ring and the fast commits is not used");
    assert_eq!(mk(0x31, None), None);
    assert_eq!(mk(0x31, Some(u32::MAX)), None, "left over from an older transaction");
    assert!(matches!(mk(0x31, Some(0)), Some(Error::Unsupported(_))));
    assert_eq!(mk(0x51, None), Some(Error::Unsupported("journal features")));
}
