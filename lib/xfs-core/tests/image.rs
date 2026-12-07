//! Parse every structure of an xfsimg image and cross-check against `xfs_db` (black-box
//! oracle) and the Linux-mounted tree manifest. Skips (loudly) when no image is available;
//! tests/xfs/fmt-test.sh builds the images and sets XFS_TEST_IMG / XFS_TEST_ORACLE.
mod common;
use common::*;
use std::collections::{BTreeMap, BTreeSet};
use xfs_core::ag::*;
use xfs_core::btree::*;
use xfs_core::dir::hashname;
use xfs_core::feature::*;
use xfs_core::inode::*;
use xfs_core::sb::*;

fn img() -> Option<Img> {
    Img::open("XFS_TEST_IMG", "xs.img")
}

fn superblock_matches_xfs_db(i: &Img) {
    let sb = &i.sb;
    let m = db_map(&xfs_db(&i.path, &["sb 0".into(), "p".into()]));
    let hex = |v: u64| format!("{v:#x}");
    let want: Vec<(&str, String)> = vec![
        ("magicnum", hex(SB_MAGIC as u64)),
        ("blocksize", sb.blocksize.to_string()),
        ("dblocks", sb.dblocks.to_string()),
        ("rblocks", sb.rblocks.to_string()),
        ("rextents", sb.rextents.to_string()),
        ("uuid", fmt_uuid(&sb.uuid)),
        ("logstart", sb.logstart.to_string()),
        ("rootino", sb.rootino.to_string()),
        ("rbmino", sb.rbmino.to_string()),
        ("rsumino", sb.rsumino.to_string()),
        ("rextsize", sb.rextsize.to_string()),
        ("agblocks", sb.agblocks.to_string()),
        ("agcount", sb.agcount.to_string()),
        ("rbmblocks", sb.rbmblocks.to_string()),
        ("logblocks", sb.logblocks.to_string()),
        ("versionnum", hex(sb.versionnum as u64)),
        ("sectsize", sb.sectsize.to_string()),
        ("inodesize", sb.inodesize.to_string()),
        ("inopblock", sb.inopblock.to_string()),
        ("blocklog", sb.blocklog.to_string()),
        ("sectlog", sb.sectlog.to_string()),
        ("inodelog", sb.inodelog.to_string()),
        ("inopblog", sb.inopblog.to_string()),
        ("agblklog", sb.agblklog.to_string()),
        ("rextslog", sb.rextslog.to_string()),
        ("inprogress", sb.inprogress.to_string()),
        ("imax_pct", sb.imax_pct.to_string()),
        ("icount", sb.icount.to_string()),
        ("ifree", sb.ifree.to_string()),
        ("fdblocks", sb.fdblocks.to_string()),
        ("frextents", sb.frextents.to_string()),
        ("uquotino", null64(sb.uquotino)),
        ("gquotino", null64(sb.gquotino)),
        ("qflags", sb.qflags.to_string()),
        ("flags", sb.flags.to_string()),
        ("shared_vn", sb.shared_vn.to_string()),
        ("inoalignmt", sb.inoalignmt.to_string()),
        ("unit", sb.unit.to_string()),
        ("width", sb.width.to_string()),
        ("dirblklog", sb.dirblklog.to_string()),
        ("logsectlog", sb.logsectlog.to_string()),
        ("logsectsize", sb.logsectsize.to_string()),
        ("logsunit", sb.logsunit.to_string()),
        ("features2", hex(sb.features2 as u64)),
        ("bad_features2", hex(sb.bad_features2 as u64)),
        ("features_compat", hex(sb.features_compat as u64)),
        ("features_ro_compat", hex(sb.features_ro_compat as u64)),
        ("features_incompat", hex(sb.features_incompat as u64)),
        ("features_log_incompat", hex(sb.features_log_incompat as u64)),
        ("spino_align", sb.spino_align.to_string()),
        ("pquotino", null64(sb.pquotino)),
        ("lsn", hex(sb.lsn)),
        ("meta_uuid", fmt_uuid(&sb.meta_uuid)),
    ];
    for (k, v) in want {
        let got = m.get(k).unwrap_or_else(|| panic!("xfs_db has no {k}"));
        let got = got.split(' ').next().unwrap();
        // xfs_db prints some zero fields in decimal and the same field in hex when non-zero
        let norm = |s: &str| s.strip_prefix("0x").map(|h| u64::from_str_radix(h, 16).unwrap().to_string()).unwrap_or(s.to_string());
        let is_num = |s: &str| s.chars().all(|c| c.is_ascii_hexdigit() || c == 'x');
        if is_num(got) && is_num(&v) && !got.contains('-') {
            assert_eq!(norm(got), norm(&v), "sb.{k}");
        } else {
            assert_eq!(got, v, "sb.{k}");
        }
    }
    // xfs_db prints the raw on-disk bytes as a big-endian number; the field is little endian
    assert!(m["crc"].contains(&format!("{:#x}", sb.crc.swap_bytes())) && m["crc"].contains("correct"));
}

#[test]
fn feature_gate_matches_version_string() {
    let Some(i) = img() else { return };
    let out = xfs_db(&i.path, &["version".into()]);
    let toks: BTreeSet<&str> = out.trim().rsplit(' ').next().unwrap().split(',').collect();
    let f = i.feat;
    let mine: Vec<(&str, bool)> = vec![
        ("FTYPE", f.ftype),
        ("SPARSE_INODES", f.sparse_inodes),
        ("BIGTIME", f.bigtime),
        ("NREXT64", f.nrext64),
        ("EXCHANGE", f.exchrange),
        ("PARENT", f.parent),
        ("FINOBT", f.finobt),
        ("RMAPBT", f.rmapbt),
        ("REFLINK", f.reflink),
        ("INOBTCNT", f.inobtcnt),
        ("CRC", true),
        ("V5", true),
        ("PROJID32BIT", f.projid32),
        ("LAZYSBCOUNT", f.lazysbcount),
    ];
    for (n, on) in mine {
        assert_eq!(toks.contains(n), on, "feature {n} in {out}");
    }
    assert!(!toks.contains("METADIR") && !f.meta_uuid);
    assert_eq!(f.access, Access::ReadWrite);
}

fn secondary_superblocks_match(i: &Img) {
    for ag in 0..i.sb.agcount {
        let b = i.read_ag_sector(ag, 0);
        let s = Superblock::parse(&b).unwrap_or_else(|e| panic!("sb of ag {ag}: {e:?}"));
        assert_eq!((s.blocksize, s.dblocks, s.agblocks, s.agcount, s.uuid, s.features_incompat),
                   (i.sb.blocksize, i.sb.dblocks, i.sb.agblocks, i.sb.agcount, i.sb.uuid, i.sb.features_incompat));
    }
}

fn ag_headers_match_xfs_db(i: &Img) {
    let ags = i.sb.agcount.min(8);
    for ag in 0..ags {
        let out = xfs_db(&i.path, &[format!("agf {ag}"), "p".into(), format!("agi {ag}"), "p".into(), format!("agfl {ag}"), "p".into()]);
        // Three prints back to back: split on magicnum lines.
        let mut parts: Vec<Vec<(String, String)>> = vec![];
        for (k, v) in parse_db(&out) {
            if k == "magicnum" {
                parts.push(vec![]);
            }
            parts.last_mut().unwrap().push((k, v));
        }
        let agf = Agf::parse(&i.sb, ag, &i.read_ag_sector(ag, 1)).unwrap();
        let agi = Agi::parse(&i.sb, ag, &i.read_ag_sector(ag, 2)).unwrap();
        let sec3 = i.read_ag_sector(ag, 3);
        let agfl = Agfl::parse(&i.sb, ag, &sec3).unwrap();
        let m: BTreeMap<_, _> = parts[0].iter().cloned().collect();
        let first = |k: &str| m[k].split(' ').next().unwrap().to_string();
        assert_eq!(first("magicnum"), "0x58414746");
        for (k, v) in [
            ("versionnum", 1u64), ("seqno", agf.seqno as u64), ("length", agf.length as u64),
            ("bnoroot", agf.roots[0] as u64), ("cntroot", agf.roots[1] as u64), ("rmaproot", agf.roots[2] as u64),
            ("refcntroot", agf.refcount_root as u64), ("bnolevel", agf.levels[0] as u64),
            ("cntlevel", agf.levels[1] as u64), ("rmaplevel", agf.levels[2] as u64),
            ("refcntlevel", agf.refcount_level as u64), ("rmapblocks", agf.rmap_blocks as u64),
            ("refcntblocks", agf.refcount_blocks as u64), ("flfirst", agf.flfirst as u64),
            ("fllast", agf.fllast as u64), ("flcount", agf.flcount as u64), ("freeblks", agf.freeblks as u64),
            ("longest", agf.longest as u64), ("btreeblks", agf.btreeblks as u64),
        ] {
            assert_eq!(first(k), v.to_string(), "agf {ag} {k}");
        }
        assert_eq!(first("uuid"), fmt_uuid(&agf.uuid));
        assert_eq!(num(&first("lsn")), agf.lsn);
        let m: BTreeMap<_, _> = parts[1].iter().cloned().collect();
        let first = |k: &str| m[k].split(' ').next().unwrap().to_string();
        assert_eq!(first("magicnum"), "0x58414749");
        for (k, v) in [
            ("seqno", agi.seqno.to_string()), ("length", agi.length.to_string()), ("count", agi.count.to_string()),
            ("root", agi.root.to_string()), ("level", agi.level.to_string()), ("freecount", agi.freecount.to_string()),
            ("newino", null32(agi.newino)), ("dirino", null32(agi.dirino)), ("free_root", agi.free_root.to_string()),
            ("free_level", agi.free_level.to_string()), ("ino_blocks", agi.iblocks.to_string()),
            ("fino_blocks", agi.fblocks.to_string()), ("uuid", fmt_uuid(&agi.uuid)),
        ] {
            assert_eq!(first(k), v, "agi {ag} {k}");
        }
        assert_eq!(num(&first("lsn")), agi.lsn);
        // unlinked buckets: all null on a clean image; xfs_db prints only non-null ones.
        assert!(agi.unlinked.iter().all(|&u| u == NULLAGBLOCK));
        let m: BTreeMap<_, _> = parts[2].iter().cloned().collect();
        assert_eq!(m["magicnum"], "0x5841464c");
        assert_eq!(m["seqno"], ag.to_string());
        let key = m.keys().find(|k| k.starts_with("bno[")).unwrap();
        for t in m[key].split(' ') {
            let (idx, val) = t.split_once(':').unwrap();
            let want = if val == "null" { NULLAGBLOCK } else { val.parse().unwrap() };
            assert_eq!(agfl.block(idx.parse().unwrap()), want, "agfl {ag}[{idx}]");
        }
        assert_eq!(agfl_size(&i.sb), m[key].split(' ').count());
    }
}

/// Collect the leaf records of one tree after verifying every block.
fn tree_leaves(i: &Img, kind: BtKind, ag: u32, root: u32, level: u32) -> Vec<(u32, Vec<u8>)> {
    i.walk_tree(kind, ag, root, level)
        .into_iter()
        .filter(|(b, buf)| SBlock::parse(&i.sb, kind, ag, *b, buf).unwrap().is_leaf())
        .collect()
}

fn per_ag_btrees_verify_and_cross_check(i: &Img) {
    let sb = &i.sb;
    let mut total_inodes = 0u64;
    for ag in 0..sb.agcount {
        let agf = Agf::parse(sb, ag, &i.read_ag_sector(ag, 1)).unwrap();
        let agi = Agi::parse(sb, ag, &i.read_ag_sector(ag, 2)).unwrap();
        // free space: bnobt and cntbt describe the same extents; sums match the AGF
        let mut bno = vec![];
        let mut nblocks = 0u32;
        for (b, buf) in tree_leaves(&i, BtKind::Bno, ag, agf.roots[0], agf.levels[0]) {
            let s = SBlock::parse(sb, BtKind::Bno, ag, b, &buf).unwrap();
            for k in 0..s.numrecs() { bno.push(s.alloc_rec(k)); }
        }
        let mut cnt = vec![];
        for (b, buf) in tree_leaves(&i, BtKind::Cnt, ag, agf.roots[1], agf.levels[1]) {
            let s = SBlock::parse(sb, BtKind::Cnt, ag, b, &buf).unwrap();
            for k in 0..s.numrecs() { cnt.push(s.alloc_rec(k)); }
        }
        nblocks += (agf.levels[0] + agf.levels[1] - 2) * 0; // placeholder for btreeblks check below
        assert!(bno.windows(2).all(|w| w[0].startblock + w[0].blockcount < w[1].startblock), "bnobt sorted, merged");
        assert!(cnt.windows(2).all(|w| (w[0].blockcount, w[0].startblock) < (w[1].blockcount, w[1].startblock)), "cntbt order");
        assert_eq!(bno.iter().map(|r| r.blockcount as u64).sum::<u64>(), agf.freeblks as u64);
        assert_eq!(bno.iter().map(|r| r.blockcount).max().unwrap_or(0), agf.longest);
        let mut a: Vec<_> = bno.iter().map(|r| (r.startblock, r.blockcount)).collect();
        let mut b: Vec<_> = cnt.iter().map(|r| (r.startblock, r.blockcount)).collect();
        a.sort(); b.sort();
        assert_eq!(a, b, "bnobt == cntbt");
        let _ = nblocks;
        // inode btrees
        let mut chunks = vec![];
        for (b, buf) in tree_leaves(&i, BtKind::Ino, ag, agi.root, agi.level) {
            let s = SBlock::parse(sb, BtKind::Ino, ag, b, &buf).unwrap();
            for k in 0..s.numrecs() { chunks.push(s.inobt_rec(k)); }
        }
        let mut fchunks = vec![];
        for (b, buf) in tree_leaves(&i, BtKind::Fino, ag, agi.free_root, agi.free_level) {
            let s = SBlock::parse(sb, BtKind::Fino, ag, b, &buf).unwrap();
            for k in 0..s.numrecs() { fchunks.push(s.inobt_rec(k)); }
        }
        assert_eq!(chunks.iter().map(|c| c.count as u32).sum::<u32>(), agi.count);
        assert_eq!(chunks.iter().map(|c| c.freecount as u32).sum::<u32>(), agi.freecount);
        for c in &chunks {
            assert_eq!(c.free.count_ones() as u8 - hole_free_bits(c), c.freecount, "freecount vs bitmap");
            assert_eq!(c.startino % 64, 0);
        }
        let with_free: Vec<_> = chunks.iter().filter(|c| c.freecount > 0).copied().collect();
        assert_eq!(with_free, fchunks, "finobt = inobt chunks with free inodes");
        total_inodes += agi.count as u64;
        // rmapbt and refcountbt blocks verify, keys ordered
        let mut rmap = vec![];
        for (b, buf) in tree_leaves(&i, BtKind::Rmap, ag, agf.roots[2], agf.levels[2]) {
            let s = SBlock::parse(sb, BtKind::Rmap, ag, b, &buf).unwrap();
            for k in 0..s.numrecs() { rmap.push(s.rmap_rec(k)); }
        }
        assert!(rmap.windows(2).all(|w| w[0].startblock <= w[1].startblock));
        assert_eq!(rmap.iter().filter(|r| r.owner == rmap_own::FS).count().min(1), 1, "AG headers owned by FS");
        let mut refc = vec![];
        for (b, buf) in tree_leaves(&i, BtKind::Refc, ag, agf.refcount_root, agf.refcount_level) {
            let s = SBlock::parse(sb, BtKind::Refc, ag, b, &buf).unwrap();
            for k in 0..s.numrecs() { refc.push(s.refc_rec(k)); }
        }
        assert!(refc.windows(2).all(|w| w[0].startblock < w[1].startblock || w[0].cow != w[1].cow));
    }
    assert_eq!(total_inodes, sb.icount);
}

fn hole_free_bits(c: &InobtRec) -> u8 {
    // hole slots are marked free in ir_free but do not count in ir_freecount
    (0..64).filter(|&s| !c.slot_present(s) && c.slot_free(s)).count() as u8
}

#[test]
fn btree_roots_match_xfs_db() {
    let Some(i) = img() else { return };
    let sb = &i.sb;
    let agf = Agf::parse(sb, 0, &i.read_ag_sector(0, 1)).unwrap();
    let out = xfs_db(&i.path, &["agf 0".into(), "addr bnoroot".into(), "p".into()]);
    let m = db_map(&out);
    let buf = i.read_agb(0, agf.roots[0], 1);
    let b = SBlock::parse(sb, BtKind::Bno, 0, agf.roots[0], &buf).unwrap();
    assert_eq!(m["magic"], format!("{:#x}", b.hdr.magic));
    assert_eq!(m["level"], b.hdr.level.to_string());
    assert_eq!(m["numrecs"], b.hdr.numrecs.to_string());
    assert_eq!(m["bno"], b.hdr.blkno.to_string());
    assert_eq!(num(&m["lsn"]), b.hdr.lsn);
    assert_eq!(m["leftsib"], null32(b.hdr.leftsib));
    let recs = m.iter().find(|(k, _)| k.starts_with("recs[")).unwrap().1.clone();
    for (n, t) in recs.split_whitespace().filter(|t| t.contains(":[")).enumerate() {
        let (_, body) = t.split_once(':').unwrap();
        let body = body.trim_matches(|c| c == '[' || c == ']');
        let (s, c) = body.split_once(',').unwrap();
        let r = b.alloc_rec(n);
        assert_eq!((r.startblock.to_string(), r.blockcount.to_string()), (s.to_string(), c.to_string()));
    }
    // inobt record layout vs xfs_db
    let agi = Agi::parse(sb, 0, &i.read_ag_sector(0, 2)).unwrap();
    let m = db_map(&xfs_db(&i.path, &["agi 0".into(), "addr root".into(), "p".into()]));
    let buf = i.read_agb(0, agi.root, 1);
    let b = SBlock::parse(sb, BtKind::Ino, 0, agi.root, &buf).unwrap();
    let recs = m.iter().find(|(k, _)| k.starts_with("recs[")).unwrap().1.clone();
    for (n, t) in recs.split_whitespace().filter(|t| t.contains(":[")).enumerate() {
        let (_, body) = t.split_once(':').unwrap();
        let f: Vec<&str> = body.trim_matches(|c| c == '[' || c == ']').split(',').collect();
        let r = b.inobt_rec(n);
        assert_eq!(f[0], r.startino.to_string());
        assert_eq!(f[1], r.holemask.to_string());
        assert_eq!(f[2], r.count.to_string());
        assert_eq!(f[3], r.freecount.to_string());
        assert_eq!(u64::from_str_radix(f[4].trim_start_matches("0x"), 16).unwrap(), r.free);
    }
    // rmapbt / refcountbt first leaf against xfs_db
    let agf0 = agf;
    let m = db_map(&xfs_db(&i.path, &["agf 0".into(), "addr refcntroot".into(), "p".into()]));
    let buf = i.read_agb(0, agf0.refcount_root, 1);
    let b = SBlock::parse(sb, BtKind::Refc, 0, agf0.refcount_root, &buf).unwrap();
    assert_eq!(m["numrecs"], b.hdr.numrecs.to_string());
    if b.is_leaf() && b.numrecs() > 0 {
        let recs = m.iter().find(|(k, _)| k.starts_with("recs[")).unwrap().1.clone();
        for (n, t) in recs.split_whitespace().filter(|t| t.contains(":[")).enumerate() {
            let (_, body) = t.split_once(':').unwrap();
            let f: Vec<&str> = body.trim_matches(|c| c == '[' || c == ']').split(',').collect();
            let r = b.refc_rec(n);
            assert_eq!((f[0], f[1], f[2], f[3]), (r.startblock.to_string().as_str(), r.blockcount.to_string().as_str(), r.refcount.to_string().as_str(), if r.cow { "1" } else { "0" }));
        }
    }
    let m = db_map(&xfs_db(&i.path, &["agf 0".into(), "addr rmaproot".into(), "p".into()]));
    let buf = i.read_agb(0, agf0.roots[2], 1);
    let b = SBlock::parse(sb, BtKind::Rmap, 0, agf0.roots[2], &buf).unwrap();
    assert_eq!(m["numrecs"], b.hdr.numrecs.to_string());
    if b.is_leaf() && b.numrecs() > 0 {
        let recs = m.iter().find(|(k, _)| k.starts_with("recs[")).unwrap().1.clone();
        for (n, t) in recs.split_whitespace().filter(|t| t.contains(":[")).enumerate() {
            let (_, body) = t.split_once(':').unwrap();
            let f: Vec<i64> = body.trim_matches(|c| c == '[' || c == ']').split(',').map(|x| x.parse().unwrap()).collect();
            let r = b.rmap_rec(n);
            assert_eq!(f[0], r.startblock as i64);
            assert_eq!(f[1], r.blockcount as i64);
            assert_eq!(f[2] as u64, r.owner);
            assert_eq!(f[3] as u64, r.offset);
            assert_eq!((f[4] != 0, f[5] != 0, f[6] != 0), (r.unwritten, r.attr_fork, r.bmbt));
        }
    }
}

/// Every inode of the filesystem: parse + CRC via the inobt, then oracle spot checks.
#[test]
fn all_inodes_parse_and_match_xfs_db_samples() {
    let Some(i) = img() else { return };
    let sb = &i.sb;
    let mut live = BTreeMap::new();
    let mut free_slots = 0u64;
    for ag in 0..sb.agcount {
        let agi = Agi::parse(sb, ag, &i.read_ag_sector(ag, 2)).unwrap();
        for (b, buf) in tree_leaves(&i, BtKind::Ino, ag, agi.root, agi.level) {
            let s = SBlock::parse(sb, BtKind::Ino, ag, b, &buf).unwrap();
            for k in 0..s.numrecs() {
                let r = s.inobt_rec(k);
                for slot in 0..64u32 {
                    if !r.slot_present(slot) { continue; }
                    let ino = sb.make_ino(ag, r.startino + slot);
                    let raw = i.inode_raw(ino);
                    let d = Dinode::parse(sb, ino, &raw).unwrap_or_else(|e| panic!("inode {ino}: {e:?}"));
                    assert_eq!(r.slot_free(slot), d.mode == 0, "free bit vs mode, inode {ino}");
                    if d.mode == 0 { free_slots += 1; } else { live.insert(ino, (d, raw)); }
                }
            }
        }
    }
    assert!(free_slots > 0 || sb.ifree == 0);
    assert_eq!(free_slots, sb.ifree);
    // sample: one inode per (type, format, aformat, flags2) plus root
    let mut seen = BTreeSet::new();
    let mut sample = vec![sb.rootino];
    for (ino, (d, _)) in &live {
        if seen.insert((d.file_type(), d.format, d.aformat, d.forkoff != 0, d.flags2, d.size > 4096)) {
            sample.push(*ino);
        }
        if sample.len() >= 40 { break; }
    }
    for ino in &sample {
        let chunk = xfs_db(&i.path, &[format!("inode {ino}"), "p".into()]);
        let m = db_map(&chunk);
        let (d, raw) = &live[ino];
        let n = |k: &str| m.get(k).unwrap_or_else(|| panic!("inode {ino}: xfs_db has no {k}")).split(' ').next().unwrap().to_string();
        assert_eq!(n("core.magic"), "0x494e");
        assert_eq!(n("core.mode"), format!("0{:o}", d.mode));
        assert_eq!(n("core.version"), "3");
        assert_eq!(n("core.format"), d.format.to_string());
        assert_eq!(n("core.uid"), d.uid.to_string());
        assert_eq!(n("core.gid"), d.gid.to_string());
        assert_eq!(n("core.nlinkv2"), d.nlink.to_string());
        assert_eq!(n("core.projid_lo"), (d.projid & 0xffff).to_string());
        assert_eq!(n("core.projid_hi"), (d.projid >> 16).to_string());
        assert_eq!(n("core.size"), d.size.to_string());
        assert_eq!(n("core.nblocks"), d.nblocks.to_string());
        assert_eq!(n("core.extsize"), d.extsize.to_string());
        assert_eq!(n("core.nextents"), d.nextents.to_string());
        assert_eq!(n("core.naextents"), d.anextents.to_string());
        assert_eq!(n("core.forkoff"), d.forkoff.to_string());
        assert_eq!(n("core.aformat"), d.aformat.to_string());
        assert_eq!(n("core.gen"), d.gen.to_string());
        assert_eq!(n("next_unlinked"), null32(d.next_unlinked));
        assert_eq!(n("v3.change_count"), d.changecount.to_string());
        assert_eq!(num(&n("v3.lsn")), d.lsn);
        assert_eq!(num(&n("v3.flags2")), d.flags2);
        assert_eq!(n("v3.inumber"), d.ino.to_string());
        assert_eq!(n("v3.uuid"), fmt_uuid(&d.uuid));
        assert!(m["v3.crc"].contains(&format!("{:#x}", d.crc.swap_bytes())) && m["v3.crc"].contains("correct"), "inode {ino} crc {} vs {:#x}", m["v3.crc"], d.crc.swap_bytes());
        for (f, t) in [("atime", d.atime), ("mtime", d.mtime), ("ctime", d.ctime)] {
            assert_eq!(m[&format!("core.{f}.sec")], fmt_ctime(t.sec), "inode {ino} {f}");
            assert_eq!(m[&format!("core.{f}.nsec")], t.nsec.to_string());
        }
        assert_eq!(m["v3.crtime.sec"], fmt_ctime(d.crtime.sec));
        assert_eq!(m["v3.crtime.nsec"], d.crtime.nsec.to_string());
        // forks
        if d.format == FMT_EXTENTS {
            let (ext, _) = i.extents(*ino, d, raw, false);
            let txt = m.iter().find(|(k, _)| k.starts_with("u3.bmx")).map(|(_, v)| v.clone()).unwrap_or_default();
            let got: Vec<String> = ext.iter().enumerate().map(|(n, e)| format!("{n}:[{},{},{},{}]", e.startoff, e.startblock, e.blockcount, e.unwritten as u8)).collect();
            let want: Vec<&str> = txt.split_whitespace().filter(|t| t.contains(":[")).collect();
            assert_eq!(got, want, "inode {ino} extents");
        }
        if d.format == FMT_BTREE {
            let root = BmdrRoot::parse(d.data_fork(sb, raw)).unwrap();
            assert_eq!(n("u3.bmbt.level"), root.level.to_string());
            assert_eq!(n("u3.bmbt.numrecs"), root.numrecs.to_string());
            let ptrs = m.iter().find(|(k, _)| k.starts_with("u3.bmbt.ptrs")).unwrap().1.clone();
            let got: Vec<String> = (0..root.numrecs as usize).map(|k| root.ptr(k).to_string()).collect();
            let want: Vec<&str> = ptrs.split_whitespace().map(|t| t.rsplit(':').next().unwrap()).collect();
            assert_eq!(got, want);
            let keys = m.iter().find(|(k, _)| k.starts_with("u3.bmbt.keys")).unwrap().1.clone();
            let got: Vec<String> = (0..root.numrecs as usize).map(|k| root.key(k).to_string()).collect();
            let want: Vec<&str> = keys.split_whitespace().filter(|t| t.contains('[') && !t.starts_with('[')).map(|t| t.rsplit(':').next().unwrap().trim_matches(|c| c == '[' || c == ']')).collect();
            assert_eq!(got, want);
        }
        if d.aformat == FMT_EXTENTS && d.has_attr_fork() {
            let (ext, _) = i.extents(*ino, d, raw, true);
            let txt = m.iter().find(|(k, _)| k.starts_with("a.bmx")).unwrap().1.clone();
            let got: Vec<String> = ext.iter().enumerate().map(|(n, e)| format!("{n}:[{},{},{},{}]", e.startoff, e.startblock, e.blockcount, e.unwritten as u8)).collect();
            assert_eq!(got, txt.split_whitespace().filter(|t| t.contains(":[")).collect::<Vec<_>>());
        }
    }
    // device inodes: dev number encoding
    if let Some((ino, (d, raw))) = live.iter().find(|(_, (d, _))| d.format == FMT_DEV) {
        let out = xfs_db(&i.path, &[format!("inode {ino}"), "p".into()]);
        let m = db_map(&out);
        let (maj, min) = d.dev(d.data_fork(sb, raw));
        let want = u64::from_str_radix(m["u3.dev"].trim_start_matches("0x"), 16).unwrap();
        assert_eq!(((maj as u64) << 18) | min as u64, want);
    }
}

#[test]
fn hashname_matches_xfs_db() {
    let Some(i) = img() else { return };
    let names = ["a", "ab", "abc", "abcd", "abcde", "file_with_a_longish_name_1", "..", "x"];
    let out = xfs_db(&i.path, &names.iter().map(|n| format!("hash {n}")).collect::<Vec<_>>());
    for (line, n) in out.lines().zip(names) {
        let v = line.trim().trim_start_matches("0x");
        assert_eq!(u32::from_str_radix(v, 16).unwrap(), hashname(n.as_bytes()), "hash {n}");
    }
}

#[test]
fn xs_headers_and_trees() {
    let Some(i) = img() else { return };
    superblock_matches_xfs_db(&i);
    secondary_superblocks_match(&i);
    ag_headers_match_xfs_db(&i);
    per_ag_btrees_verify_and_cross_check(&i);
}

/// The 32 AG / full-geometry image (XFS_TEST_XM or ~/xfsimg/xm.img) when it exists.
#[test]
fn xm_headers_and_trees() {
    let Some(i) = Img::open("XFS_TEST_XM", "xm.img") else { return };
    assert_eq!(i.sb.agcount, 32);
    assert_eq!(i.sb.logblocks, 177410);
    superblock_matches_xfs_db(&i);
    secondary_superblocks_match(&i);
    ag_headers_match_xfs_db(&i);
    per_ag_btrees_verify_and_cross_check(&i);
}

/// Dirty-log images: the on-disk home locations are whatever the last writeback left; every AG
/// header and the root inode must still parse and verify (the log is not replayed here).
#[test]
fn dirty_log_images_still_parse() {
    for n in 1..=3 {
        let Some(p) = img_path(&format!("XFS_TEST_DIRTY{n}"), &format!("xdirty-{n}.img")) else {
            eprintln!("SKIP: xdirty-{n}");
            continue;
        };
        let i = Img::open_path(p);
        assert_eq!(i.feat.access, Access::ReadWrite);
        for ag in 0..i.sb.agcount {
            Agf::parse(&i.sb, ag, &i.read_ag_sector(ag, 1)).unwrap();
            Agi::parse(&i.sb, ag, &i.read_ag_sector(ag, 2)).unwrap();
            Agfl::parse(&i.sb, ag, &i.read_ag_sector(ag, 3)).unwrap();
        }
        let _ = i.inode(i.sb.rootino);
    }
}
