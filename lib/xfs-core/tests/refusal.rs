//! Corrupt-CRC, misplaced-block and unknown-feature refusals, on blocks taken from the image.
mod common;
use common::*;
use xfs_core::ag::*;
use xfs_core::attr::*;
use xfs_core::btree::*;
use xfs_core::crc::*;
use xfs_core::dir::*;
use xfs_core::error::Error;
use xfs_core::feature::*;
use xfs_core::inode::*;
use xfs_core::sb::*;

fn img() -> Option<Img> {
    Img::open("XFS_TEST_IMG", "xs.img")
}

#[test]
fn crc32c_known_vectors() {
    assert_eq!(crc32c(b"123456789"), 0xE306_9283);
    assert_eq!(crc32c(b""), 0);
    // zero-filled block with its CRC field set round-trips
    let mut b = vec![0u8; 512];
    b[0] = 0x58;
    update_cksum(&mut b, 224);
    assert!(verify_cksum(&b, 224));
    b[300] ^= 1;
    assert!(!verify_cksum(&b, 224));
    assert!(!verify_cksum(&b[..100], 224)); // short buffer: no panic, no match
}

fn flip(buf: &[u8], at: usize) -> Vec<u8> {
    let mut b = buf.to_vec();
    b[at] ^= 0x40;
    b
}

fn sb_sector(i: &Img) -> Vec<u8> {
    i.read(0, i.sb.sectsize as usize)
}

fn with_sb(i: &Img, f: impl FnOnce(&mut Vec<u8>)) -> Vec<u8> {
    let mut b = sb_sector(i);
    f(&mut b);
    update_cksum(&mut b, SB_CRC_OFF);
    b
}

#[test]
fn superblock_refusals() {
    let Some(i) = img() else { return };
    let good = sb_sector(&i);
    assert!(Superblock::open(&good).is_ok());
    // corrupt CRC (flip a byte in an unused tail and in a live field)
    assert_eq!(Superblock::parse(&flip(&good, 300)).unwrap_err(), Error::BadCrc);
    assert_eq!(Superblock::parse(&flip(&good, 8)).unwrap_err(), Error::BadCrc);
    let mut m = good.clone();
    m[0] = 0;
    assert_eq!(Superblock::parse(&m).unwrap_err(), Error::BadMagic);
    assert_eq!(Superblock::parse(&good[..100]).unwrap_err(), Error::Short);
    // an unknown-feature superblock with a stale CRC is still refused (by the CRC)
    assert_eq!(Superblock::parse(&flip(&good, 216)).unwrap_err(), Error::BadCrc);

    let set = |off: usize, v: u32| move |b: &mut Vec<u8>| b[off..off + 4].copy_from_slice(&v.to_be_bytes());
    let incompat = |bits: u32| with_sb(&i, set(216, i.sb.features_incompat | bits));
    // unknown incompat bit: structure parses, the gate (and open) refuse
    let b = incompat(0x8000_0000);
    let sb = Superblock::parse(&b).unwrap();
    assert_eq!(sb.gate().unwrap_err(), Error::UnknownIncompat(0x8000_0000));
    assert_eq!(Superblock::open(&b).unwrap_err(), Error::UnknownIncompat(0x8000_0000));
    assert_eq!(Superblock::open(&incompat(0x0800_1000)).unwrap_err(), Error::UnknownIncompat(0x0800_1000));
    // documented but unsupported
    for bit in [INCOMPAT_NEEDSREPAIR, INCOMPAT_METADIR, INCOMPAT_ZONED, INCOMPAT_ZONE_GAPS] {
        assert!(matches!(Superblock::open(&incompat(bit)).unwrap_err(), Error::Unsupported(_)), "bit {bit:#x}");
    }
    // log incompat: unknown refused, the known xattr bit accepted
    let b = with_sb(&i, set(220, 0x8));
    assert_eq!(Superblock::open(&b).unwrap_err(), Error::UnknownLogIncompat(0x8));
    let (_, f) = Superblock::open(&with_sb(&i, set(220, LOG_INCOMPAT_XATTRS))).unwrap();
    assert!(f.log_xattrs);
    // ro_compat: unknown downgrades to read-only; compat: ignored
    let (_, f) = Superblock::open(&with_sb(&i, set(212, i.sb.features_ro_compat | 0x100))).unwrap();
    assert_eq!(f.access, Access::ReadOnly);
    let (_, f) = Superblock::open(&with_sb(&i, set(208, 0x1))).unwrap();
    assert_eq!(f.access, Access::ReadWrite);
    // V4 and structural nonsense
    let b = with_sb(&i, |b| b[100..102].copy_from_slice(&((i.sb.versionnum & !0xf) | 4).to_be_bytes()));
    assert!(matches!(Superblock::parse(&b).unwrap_err(), Error::Unsupported(_)));
    let b = with_sb(&i, |b| b[4..8].copy_from_slice(&3000u32.to_be_bytes()));
    assert_eq!(Superblock::parse(&b).unwrap_err(), Error::BadField("blocksize"));
    let b = with_sb(&i, |b| b[200..204].copy_from_slice(&0u32.to_be_bytes()));
    assert!(Superblock::parse(&b).is_err()); // CRC feature bit cleared
    let b = with_sb(&i, |b| b[16..24].copy_from_slice(&1u64.to_be_bytes())); // rblocks
    assert!(matches!(Superblock::open(&b).unwrap_err(), Error::Unsupported(_)));
    let b = with_sb(&i, |b| b[126] = 1); // inprogress
    assert_eq!(Superblock::open(&b).unwrap_err(), Error::BadField("inprogress"));
    // meta_uuid: block uuid switches to sb_meta_uuid
    let b = with_sb(&i, |b| {
        b[216..220].copy_from_slice(&(i.sb.features_incompat | INCOMPAT_META_UUID).to_be_bytes());
        b[248..264].copy_from_slice(&[7u8; 16]);
    });
    let (sb, f) = Superblock::open(&b).unwrap();
    assert!(f.meta_uuid);
    assert_eq!(sb.block_uuid(), [7u8; 16]);
}

#[test]
fn ag_header_refusals() {
    let Some(i) = img() else { return };
    let (agf, agi, agfl) = (i.read_ag_sector(1, 1), i.read_ag_sector(1, 2), i.read_ag_sector(1, 3));
    assert!(Agf::parse(&i.sb, 1, &agf).is_ok() && Agi::parse(&i.sb, 1, &agi).is_ok() && Agfl::parse(&i.sb, 1, &agfl).is_ok());
    for at in [20, 100, 400] {
        assert_eq!(Agf::parse(&i.sb, 1, &flip(&agf, at)).unwrap_err(), Error::BadCrc);
        assert_eq!(Agi::parse(&i.sb, 1, &flip(&agi, at)).unwrap_err(), Error::BadCrc);
        assert_eq!(Agfl::parse(&i.sb, 1, &flip(&agfl, at + 40)).unwrap_err(), Error::BadCrc);
    }
    // read at the wrong AG: right CRC, wrong place
    assert_eq!(Agf::parse(&i.sb, 2, &agf).unwrap_err(), Error::BadLocation);
    assert_eq!(Agi::parse(&i.sb, 0, &agi).unwrap_err(), Error::BadLocation);
    assert_eq!(Agfl::parse(&i.sb, 0, &agfl).unwrap_err(), Error::BadLocation);
    assert_eq!(Agf::parse(&i.sb, 1, &agi).unwrap_err(), Error::BadMagic);
    // wrong uuid with a fixed-up CRC
    let mut b = agf.clone();
    b[64] ^= 1;
    update_cksum(&mut b, AGF_CRC_OFF);
    assert_eq!(Agf::parse(&i.sb, 1, &b).unwrap_err(), Error::BadUuid);
}

#[test]
fn btree_block_refusals() {
    let Some(i) = img() else { return };
    let agf = Agf::parse(&i.sb, 0, &i.read_ag_sector(0, 1)).unwrap();
    let agi = Agi::parse(&i.sb, 0, &i.read_ag_sector(0, 2)).unwrap();
    for (kind, root) in [
        (BtKind::Bno, agf.roots[0]), (BtKind::Cnt, agf.roots[1]), (BtKind::Rmap, agf.roots[2]),
        (BtKind::Refc, agf.refcount_root), (BtKind::Ino, agi.root), (BtKind::Fino, agi.free_root),
    ] {
        let b = i.read_agb(0, root, 1);
        assert!(SBlock::parse(&i.sb, kind, 0, root, &b).is_ok());
        assert_eq!(SBlock::parse(&i.sb, kind, 0, root, &flip(&b, 2000)).unwrap_err(), Error::BadCrc, "{kind:?}");
        assert_eq!(SBlock::parse(&i.sb, kind, 0, root, &flip(&b, 20)).unwrap_err(), Error::BadCrc);
        assert_eq!(SBlock::parse(&i.sb, kind, 0, root + 1, &b).unwrap_err(), Error::BadLocation, "{kind:?}");
        assert_eq!(SBlock::parse(&i.sb, kind, 1, root, &b).unwrap_err(), Error::BadLocation);
        let other = if kind == BtKind::Bno { BtKind::Cnt } else { BtKind::Bno };
        assert_eq!(SBlock::parse(&i.sb, other, 0, root, &b).unwrap_err(), Error::BadMagic);
        // owner mismatch with a good CRC
        let mut m = b.clone();
        m[51] = 3;
        update_cksum(&mut m, SBLOCK_CRC_OFF);
        assert_eq!(SBlock::parse(&i.sb, kind, 0, root, &m).unwrap_err(), Error::BadOwner);
        // numrecs beyond the block
        let mut m = b.clone();
        m[6..8].copy_from_slice(&60000u16.to_be_bytes());
        update_cksum(&mut m, SBLOCK_CRC_OFF);
        assert_eq!(SBlock::parse(&i.sb, kind, 0, root, &m).unwrap_err(), Error::BadField("bb_numrecs"));
    }
}

#[test]
fn inode_fork_dir_attr_refusals() {
    let Some(i) = img() else { return };
    let all = live_inodes(&i);
    // inode core
    let (ino, d, raw) = all.iter().find(|(_, d, _)| d.is_reg()).unwrap();
    assert!(Dinode::parse(&i.sb, *ino, raw).is_ok());
    for at in [8, 60, 130, 400] {
        assert_eq!(Dinode::parse(&i.sb, *ino, &flip(raw, at)).unwrap_err(), Error::BadCrc);
    }
    assert_eq!(Dinode::parse(&i.sb, ino + 1, raw).unwrap_err(), Error::BadLocation);
    let mut m = raw.clone();
    m[4] = 2;
    update_cksum(&mut m, DINODE_CRC_OFF);
    assert_eq!(Dinode::parse(&i.sb, *ino, &m).unwrap_err(), Error::BadField("di_version"));
    let mut m = raw.clone();
    m[0] = 0;
    assert_eq!(Dinode::parse(&i.sb, *ino, &m).unwrap_err(), Error::BadMagic);
    let mut m = raw.clone();
    m[160] ^= 1;
    update_cksum(&mut m, DINODE_CRC_OFF);
    assert_eq!(Dinode::parse(&i.sb, *ino, &m).unwrap_err(), Error::BadUuid);
    let mut m = raw.clone();
    m[82] = 255; // forkoff beyond the inode
    update_cksum(&mut m, DINODE_CRC_OFF);
    assert_eq!(Dinode::parse(&i.sb, *ino, &m).unwrap_err(), Error::BadField("di_forkoff"));
    let _ = d;

    // bmbt block
    let (bino, bd, braw) = all.iter().find(|(_, d, _)| d.format == FMT_BTREE && d.is_reg()).unwrap();
    let root = BmdrRoot::parse(bd.data_fork(&i.sb, braw)).unwrap();
    let fsb = root.ptr(0);
    let daddr = i.sb.fsb_daddr(fsb);
    let blk = i.read_fsb(fsb, 1);
    assert!(BmbtBlock::parse(&i.sb, daddr, *bino, &blk).is_ok());
    assert_eq!(BmbtBlock::parse(&i.sb, daddr, *bino, &flip(&blk, 1000)).unwrap_err(), Error::BadCrc);
    assert_eq!(BmbtBlock::parse(&i.sb, daddr + 8, *bino, &blk).unwrap_err(), Error::BadLocation);
    assert_eq!(BmbtBlock::parse(&i.sb, daddr, bino + 1, &blk).unwrap_err(), Error::BadOwner);

    // directory blocks: one of each header kind that exists on the image
    let mut seen = std::collections::BTreeSet::new();
    for (dino, dd, draw) in all.iter().filter(|(_, d, _)| d.is_dir() && d.format != FMT_LOCAL) {
        let (ext, _) = i.extents(*dino, dd, draw, false);
        for e in &ext {
            let (daddr, blk) = i.read_logical(&ext, e.startoff, 1 << i.sb.dirblklog).unwrap();
            let magic = u32::from_be_bytes([blk[0], blk[1], blk[2], blk[3]]);
            let kind = if matches!(magic, DIR3_BLOCK_MAGIC | DIR3_DATA_MAGIC | DIR3_FREE_MAGIC) { magic } else { u16::from_be_bytes([blk[8], blk[9]]) as u32 };
            if !seen.insert(kind) { continue; }
            let len = i.sb.dirblksize() as usize;
            match kind {
                DIR3_BLOCK_MAGIC | DIR3_DATA_MAGIC => {
                    assert!(DataBlock::parse(&i.sb, true, daddr, *dino, &blk).is_ok());
                    assert_eq!(DataBlock::parse(&i.sb, true, daddr, *dino, &flip(&blk, len - 20)).unwrap_err(), Error::BadCrc);
                    assert_eq!(DataBlock::parse(&i.sb, true, daddr + 1, *dino, &blk).unwrap_err(), Error::BadLocation);
                    assert_eq!(DataBlock::parse(&i.sb, true, daddr, dino + 1, &blk).unwrap_err(), Error::BadOwner);
                }
                DIR3_FREE_MAGIC => {
                    assert!(FreeBlock::parse(&i.sb, daddr, *dino, &blk).is_ok());
                    assert_eq!(FreeBlock::parse(&i.sb, daddr, *dino, &flip(&blk, 100)).unwrap_err(), Error::BadCrc);
                }
                m if m == DIR3_LEAF1_MAGIC as u32 || m == DIR3_LEAFN_MAGIC as u32 => {
                    assert!(DirLeaf::parse(&i.sb, daddr, *dino, &blk).is_ok());
                    assert_eq!(DirLeaf::parse(&i.sb, daddr, *dino, &flip(&blk, 100)).unwrap_err(), Error::BadCrc);
                    assert_eq!(DirLeaf::parse(&i.sb, daddr + 8, *dino, &blk).unwrap_err(), Error::BadLocation);
                }
                m if m == DA3_NODE_MAGIC as u32 => {
                    assert!(DaNode::parse(&i.sb, daddr, *dino, &blk).is_ok());
                    assert_eq!(DaNode::parse(&i.sb, daddr, *dino, &flip(&blk, 100)).unwrap_err(), Error::BadCrc);
                }
                _ => panic!("unexpected dir block magic {kind:#x}"),
            }
        }
    }
    // the populated images carry all of block, data, free, leaf1, leafn and node blocks
    assert!(seen.len() >= 5, "dir block kinds seen: {seen:x?}");

    // attribute leaf, remote value, remote symlink
    let mut got_leaf = false;
    let mut got_remote = false;
    for (aino, ad, araw) in all.iter().filter(|(_, d, _)| d.has_attr_fork() && d.aformat == FMT_EXTENTS) {
        let (ext, _) = i.extents(*aino, ad, araw, true);
        for e in &ext {
            for l in e.startoff..e.startoff + e.blockcount as u64 {
                let (daddr, blk) = i.read_logical(&ext, l, 1).unwrap();
                if blk[8..10] == ATTR3_LEAF_MAGIC.to_be_bytes() && !got_leaf {
                    got_leaf = true;
                    assert!(AttrLeaf::parse(&i.sb, daddr, *aino, &blk).is_ok());
                    assert_eq!(AttrLeaf::parse(&i.sb, daddr, *aino, &flip(&blk, 200)).unwrap_err(), Error::BadCrc);
                    assert_eq!(AttrLeaf::parse(&i.sb, daddr + 8, *aino, &blk).unwrap_err(), Error::BadLocation);
                    assert_eq!(AttrLeaf::parse(&i.sb, daddr, aino + 1, &blk).unwrap_err(), Error::BadOwner);
                } else if blk[..4] == ATTR_RMT_MAGIC.to_be_bytes() && !got_remote {
                    got_remote = true;
                    assert!(RmtHdr::parse(&i.sb, ATTR_RMT_MAGIC, daddr, *aino, &blk).is_ok());
                    assert_eq!(RmtHdr::parse(&i.sb, ATTR_RMT_MAGIC, daddr, *aino, &flip(&blk, 500)).unwrap_err(), Error::BadCrc);
                    assert_eq!(RmtHdr::parse(&i.sb, SYMLINK_RMT_MAGIC, daddr, *aino, &blk).unwrap_err(), Error::BadMagic);
                    assert_eq!(RmtHdr::parse(&i.sb, ATTR_RMT_MAGIC, daddr, aino + 1, &blk).unwrap_err(), Error::BadOwner);
                }
            }
        }
    }
    assert!(got_leaf && got_remote);
    let (sino, sd, sraw) = all.iter().find(|(_, d, _)| d.is_symlink() && d.format == FMT_EXTENTS).unwrap();
    let (ext, _) = i.extents(*sino, sd, sraw, false);
    let (daddr, blk) = i.read_logical(&ext, ext[0].startoff, 1).unwrap();
    assert!(RmtHdr::parse(&i.sb, SYMLINK_RMT_MAGIC, daddr, *sino, &blk).is_ok());
    assert_eq!(RmtHdr::parse(&i.sb, SYMLINK_RMT_MAGIC, daddr, *sino, &flip(&blk, 300)).unwrap_err(), Error::BadCrc);
}

#[test]
fn malformed_shortform_is_rejected_not_panicking() {
    // dir: count says 3, only room for 1
    let fork = [3u8, 0, 0, 0, 0, 128, 3, 0, 0x30, b'a', b'b', b'c', 1, 0, 0, 0, 200];
    assert!(xfs_core::dir::SfDir::parse(&fork, fork.len() as u64, true).is_err());
    assert!(xfs_core::dir::SfDir::parse(&fork, 2, true).is_err());
    // attr: totsize larger than the fork, namelen overrun
    assert!(SfAttrs::parse(&[0, 200, 1, 0]).is_err());
    assert!(SfAttrs::parse(&[0, 9, 1, 0, 50, 0, 0, 1, 2]).is_err());
    assert!(SfAttrs::parse(&[]).is_err());
    assert!(ParentRec::parse(&[0; 11]).is_err());
    // timestamps
    let t = Timestamp { sec: -(1 << 31), nsec: 5 };
    assert_eq!(t.encode(true), 5);
    assert_eq!(Timestamp::decode(5, true), t);
    let t = Timestamp { sec: 4_000_000_000, nsec: 999_999_999 };
    assert_eq!(Timestamp::decode(t.encode(true), true), t);
    let t = Timestamp { sec: -1, nsec: 7 };
    assert_eq!(Timestamp::decode(t.encode(false), false), t);
    // out of range: clamped as Linux does it (values from a Linux mount), never wrapped
    for (sec, big, want) in [
        (-(1i64 << 31) - 5, true, (-(1i64 << 31), 0)),
        (16_299_260_424, true, (16_299_260_424, 123)),
        (16_299_260_425, true, (16_299_260_424, 0)),
        (i64::MAX, true, (16_299_260_424, 0)),
        (i64::MIN, true, (-(1i64 << 31), 0)),
        (1i64 << 31, false, ((1i64 << 31) - 1, 0)),
        (i64::MIN, false, (-(1i64 << 31), 0)),
    ] {
        assert_eq!(Timestamp::decode(Timestamp { sec, nsec: 123 }.encode(big), big), Timestamp { sec: want.0, nsec: want.1 });
    }
}
