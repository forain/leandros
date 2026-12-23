//! Lane xfslogsafe: every metadata block that comes from the device is verified when it is read (Linux's read
//! verifiers: magic, CRC, own address, uuid), because the home write recomputes the checksum: a block damaged on the
//! device and taken in unverified is written back valid. Needs XFS_SAFE_IMG (an image of tests/xfs/attrimg.sh, made by
//! tests/xfs/xfslogsafe-test.sh); nothing is written to it: the simulated device keeps the writes in memory.
//!
//! For one byte flipped in a block of every type (inode cluster, AGF, AGI, AGFL, bno/cnt/ino/fino btree, bmbt,
//! directory data/block/leaf, attribute leaf, remote attribute, remote symlink) the whole workload runs (chmod, xattr
//! list/get/set/remove, lookups, create/unlink/mkdir/rmdir, data writes and truncates, then unlink of everything). An
//! operation that reads the damaged block fails with EUCLEAN and writes nothing; no operation writes the damaged
//! block back with a valid checksum; each block type is caught at least once. The negative control switches the
//! read verification off (`WR_BREAK_NOREADVERIFY`, the old behaviour): the same run must be caught.
//!
//! The second campaign damages blocks in the ways a checksum does not show (the block is stamped valid again): an LSN
//! ahead of the log, another filesystem's uuid, another block's address, another owner, another level, another AG.
use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::os::unix::fs::FileExt;
use xfs_core::btree::*;
use xfs_core::dir::*;
use xfs_core::attr::*;
use xfs_core::util::{be16, be32};
use xfs_log::ops_data::DataIo;
use xfs_log::ops_ns::*;
use xfs_log::ops_ns::{mkdir, rmdir, unlink};
use xfs_log::*;

mod common;
use common::nsmodel::*;
use common::sim::*;

fn img() -> Option<Vec<String>> {
    match std::env::var("XFS_SAFE_IMG") {
        Ok(p) => Some(p.split(':').map(String::from).collect()),
        Err(_) => {
            eprintln!("SKIP: XFS_SAFE_IMG not set (run tests/xfs/xfslogsafe-test.sh)");
            None
        }
    }
}

#[derive(Clone, Debug)]
struct Target {
    kind: &'static str,
    daddr: u64,
    bb: u32,
    /// byte to flip, relative to the start of the block
    pos: usize,
    dam: Dam,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Dam {
    /// one byte flipped, the checksum left alone
    Flip,
    /// these: one header field wrong, the checksum right
    Lsn,
    Uuid,
    Addr,
    Owner,
    Level,
    Seq,
}
const FIELDS: [Dam; 6] = [Dam::Lsn, Dam::Uuid, Dam::Addr, Dam::Owner, Dam::Level, Dam::Seq];

/// (offset, length) of the header field `dam` is about in a block of `kind`; None: the type has no such field.
fn field(kind: &str, dam: Dam) -> Option<(usize, usize)> {
    // lsn, uuid, address, owner
    let h: [usize; 4] = match kind {
        "agf" => [208, 64, 0, 0],
        "agi" => [320, 296, 0, 0],
        "agfl" => [24, 8, 0, 0],
        "bnobt" | "cntbt" | "inobt" | "finobt" | "rmapbt" => [24, 32, 16, 48],
        "bmbt" => [32, 40, 24, 56],
        "dirblock" | "dirdata" | "dirfree" => [16, 24, 8, 40],
        "dirleaf1" | "dirleafn" | "danode" | "attrleaf" => [24, 32, 16, 48],
        "attrrmt" | "symlink" => [48, 16, 40, 32],
        "inode" => [0, 160, 0, 152],
        _ => return None,
    };
    let short = matches!(kind, "bnobt" | "cntbt" | "inobt" | "finobt" | "rmapbt");
    let r = match dam {
        Dam::Flip => return None,
        Dam::Lsn => (h[0], 8),
        Dam::Uuid => (h[1], 16),
        Dam::Addr => (h[2], 8),
        Dam::Owner => (h[3], if short { 4 } else { 8 }),
        Dam::Level if short || kind == "bmbt" => (4, 2),
        Dam::Seq if kind == "agf" || kind == "agi" => (8, 4),
        Dam::Seq if kind == "agfl" => (4, 4),
        _ => (0, 0),
    };
    (r.0 != 0).then_some(r)
}

fn damage(t: &Target, blk: &mut [u8], isz: usize) {
    if t.kind == "none" {
        return;
    }
    let Some((o, n)) = field(t.kind, t.dam) else {
        blk[t.pos] ^= 0xff;
        return;
    };
    let base = if t.kind == "inode" { t.pos - t.pos % isz } else { 0 };
    let f = &mut blk[base + o..base + o + n];
    match t.dam {
        // cycle + 1000: ahead of any log of these images
        Dam::Lsn => f[2] = f[2].wrapping_add(4),
        _ => f[n - 1] ^= 1,
    }
    if t.kind == "inode" {
        xfs_core::crc::update_cksum(&mut blk[base..base + isz], xfs_core::inode::DINODE_CRC_OFF);
    } else {
        let c = replay::crc_off(blk).unwrap();
        xfs_core::crc::update_cksum(blk, c);
    }
}

struct Info {
    ino: u64,
    kind: char,
    names: Vec<Vec<u8>>,
    entries: Vec<(Vec<u8>, u64, bool)>,
}

fn open(f: File, brk: u32, pre: &[(u64, [u8; 512])]) -> XLog<SimDev> {
    let sb = open_sb(&f);
    let mut dev = SimDev::new(f);
    for (d, s) in pre {
        dev.ov.insert(*d, *s);
    }
    let mut xl = XLog::open(dev, sb).expect("open log");
    xl.wr_break = brk;
    xl
}

fn inodes(xl: &XLog<SimDev>) -> Vec<Info> {
    let mut v = Vec::new();
    let all: Vec<u64> = (0..xl.sb.agcount).flat_map(|ag| (0..1024u32).map(move |i| (ag, i))).map(|(ag, i)| xl.sb.make_ino(ag, i)).collect();
    for ino in all {
        let Ok(ip) = xl.inode_view(ino) else { continue };
        if ip.len() < 100 || ip[0] != b'I' || ip[1] != b'N' || ip[4] != 3 {
            continue;
        }
        let mode = be16(&ip, 2);
        let kind = match mode & 0xf000 {
            0x4000 => 'd',
            0x8000 => 'f',
            0xa000 => 'l',
            _ => 'o',
        };
        if mode == 0 {
            continue;
        }
        let names = attr_list(xl, ino).map(|l| l.into_iter().filter(|a| a.flags & 3 == 0).map(|a| a.name).collect()).unwrap_or_default();
        let entries = if kind == 'd' {
            Dir::load(xl, ino).map(|d| d.list(xl).unwrap_or_default().into_iter().filter(|e| e.name != b"." && e.name != b"..").map(|e| (e.name, e.ino, e.ftype == FT_DIR)).collect()).unwrap_or_default()
        } else {
            vec![]
        };
        v.push(Info { ino, kind, names, entries });
    }
    v
}

fn read_sec(f: &File, d: u64, bb: u32) -> Vec<u8> {
    let mut b = vec![0u8; bb as usize * 512];
    f.read_at(&mut b, d * 512).unwrap();
    b
}

/// One block of every type the image holds (up to `per` of each, spread over the image) and inode clusters.
fn targets(f: &File, xl: &XLog<SimDev>, infos: &[Info], per: usize) -> Vec<Target> {
    let sb = &xl.sb;
    let bs = sb.blocksize as u64;
    let bb = (bs / 512) as u32;
    let mut found: BTreeMap<&'static str, Vec<Target>> = BTreeMap::new();
    let mut add = |kind: &'static str, daddr: u64, bbs: u32, pos: usize| found.entry(kind).or_default().push(Target { kind, daddr, bb: bbs, pos, dam: Dam::Flip });
    for ag in 0..sb.agcount {
        let base = sb.agb_daddr(ag, 0);
        add("agf", base + 1, 1, 150);
        add("agi", base + 2, 1, 317);
        add("agfl", base + 3, 1, 511);
    }
    let total = f.metadata().unwrap().len() / 512;
    let mut d = 0u64;
    let step = bb as u64;
    let mut buf = vec![0u8; 1 << 20];
    while d < total {
        let n = ((total - d) * 512).min(buf.len() as u64) as usize;
        f.read_at(&mut buf[..n], d * 512).unwrap();
        let mut o = 0;
        while o + 16 <= n {
            let b = &buf[o..o + 16];
            if b[..4] != [0; 4] || b[8..10] != [0; 2] {
                let m = be32(b, 0);
                let lm = be16(b, 8);
                let bd = d + (o / 512) as u64;
                let last = bs as usize - 1;
                match m {
                    MAGIC_BNOBT => add("bnobt", bd, bb, last),
                    MAGIC_CNTBT => add("cntbt", bd, bb, last),
                    MAGIC_INOBT => add("inobt", bd, bb, last),
                    MAGIC_FINOBT => add("finobt", bd, bb, last),
                    MAGIC_RMAPBT => add("rmapbt", bd, bb, last),
                    MAGIC_BMBT => add("bmbt", bd, bb, last),
                    DIR3_BLOCK_MAGIC => add("dirblock", bd, bb, last - 8),
                    DIR3_DATA_MAGIC => add("dirdata", bd, bb, last),
                    DIR3_FREE_MAGIC => add("dirfree", bd, bb, last),
                    ATTR_RMT_MAGIC => add("attrrmt", bd, bb, 100),
                    SYMLINK_RMT_MAGIC => add("symlink", bd, bb, 100),
                    _ => match lm {
                        ATTR3_LEAF_MAGIC => add("attrleaf", bd, bb, last),
                        DIR3_LEAF1_MAGIC => add("dirleaf1", bd, bb, last - 8),
                        DIR3_LEAFN_MAGIC => add("dirleafn", bd, bb, last),
                        DA3_NODE_MAGIC => add("danode", bd, bb, last),
                        _ => {}
                    },
                }
            }
            o += bs as usize;
        }
        d += (n / 512) as u64;
        let _ = step;
    }
    let mut out = Vec::new();
    for (k, mut v) in found {
        if k.ends_with("bt") {
            // the top of a tree first: every operation on the tree reads it
            let lvl = |t: &Target| be16(&read_sec(f, t.daddr, 1), 4);
            let root = v.iter().position(|t| lvl(t) == v.iter().map(|t| lvl(t)).max().unwrap()).unwrap();
            v.swap(0, root);
        }
        let len = v.len();
        let k = per.min(len);
        for i in 0..k {
            out.push(v[i * len / k].clone());
        }
    }
    // inode clusters: one inode of every kind, and neighbours share the cluster
    let mut seen = BTreeSet::new();
    for i in infos {
        let (daddr, len, off) = xl.inode_cluster(i.ino);
        if seen.insert((i.kind, daddr)) && seen.iter().filter(|(k, _)| *k == i.kind).count() <= per {
            out.push(Target { kind: "inode", daddr, bb: len, pos: off as usize + 130, dam: Dam::Flip });
        }
    }
    out
}

#[derive(Default)]
struct Report {
    violations: Vec<String>,
    /// block types for which at least one run failed with EUCLEAN
    caught: BTreeSet<&'static str>,
    present: BTreeSet<&'static str>,
    caught_dam: BTreeSet<(&'static str, Dam)>,
    present_dam: BTreeSet<(&'static str, Dam)>,
    ops: usize,
}

fn settle(xl: &mut XLog<SimDev>) -> Result<()> {
    xl.log_force()?;
    xl.ail_push_all()
}

/// Run the workload on `xl`; every step is settled, an error must be EUCLEAN (or a consequence: ENOENT...) and write nothing.
fn workload(xl: &mut XLog<SimDev>, infos: &[Info], tag: &str, rep: &mut Report, hit: &mut bool) {
    let now = nowk(1);
    let mut dio = DataIo::new(xl);
    let mut big = 0;
    for pass in 0..2 {
        for i in infos {
            let mut ops: Vec<(String, Box<dyn FnMut(&mut XLog<SimDev>, &mut DataIo) -> Result<()>>)> = Vec::new();
            let ino = i.ino;
            if pass == 0 {
                ops.push(("chmod".into(), Box::new(move |xl, _| setattr(xl, &CFG, ino, &SetAttr { mode: Some(if ino % 2 == 0 { 0o640 } else { 0o750 }), ..Default::default() }, now))));
                let names = i.names.clone();
                ops.push(("xattr_read".into(), Box::new(move |xl, _| {
                    xattr_list(xl, ino, true)?;
                    for n in &names {
                        let mut full = b"user.".to_vec();
                        full.extend_from_slice(n);
                        let _ = xattr_get(xl, ino, &full);
                    }
                    attr_list(xl, ino).map(|_| ())
                })));
                ops.push(("xattr_set".into(), Box::new(move |xl, _| {
                    xattr_set(xl, &CFG, ino, b"user.zzbig", &vec![7u8; 6000], 0, now)?;
                    xattr_set(xl, &CFG, ino, b"user.zzsmall", b"x", 0, now)
                })));
                ops.push(("xattr_remove".into(), Box::new(move |xl, _| {
                    let _ = xattr_remove(xl, &CFG, ino, b"user.zzsmall", now);
                    xattr_remove(xl, &CFG, ino, b"user.zzbig", now)
                })));
                if i.kind == 'd' {
                    let ents: Vec<Vec<u8>> = i.entries.iter().map(|e| e.0.clone()).collect();
                    ops.push(("lookup".into(), Box::new(move |xl, _| {
                        for n in &ents {
                            dir_lookup(xl, ino, n)?;
                        }
                        dir_parent(xl, ino).map(|_| ())
                    })));
                    ops.push(("create_unlink".into(), Box::new(move |xl, _| {
                        create_file(xl, &CFG, ino, b"zz0", 0o644, &CR, None, now)?;
                        unlink(xl, &CFG, ino, b"zz0", now).map(|_| ())
                    })));
                    ops.push(("mkdir_rmdir".into(), Box::new(move |xl, _| {
                        mkdir(xl, &CFG, ino, b"zzd", 0o755, &CR, None, now)?;
                        rmdir(xl, &CFG, ino, b"zzd", now).map(|_| ())
                    })));
                    if big < 3 && !i.entries.is_empty() {
                        big += 1;
                        ops.push(("dir_grow".into(), Box::new(move |xl, _| {
                            let mut made = vec![];
                            let mut res = Ok(());
                            for k in 0..120 {
                                let n = format!("zzgrow-{k:04}-xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx").into_bytes();
                                match create_file(xl, &CFG, ino, &n, 0o644, &CR, None, now) {
                                    Ok(_) => made.push(n),
                                    Err(e) => {
                                        res = Err(e);
                                        break;
                                    }
                                }
                            }
                            for n in made {
                                let _ = unlink(xl, &CFG, ino, &n, now);
                            }
                            res
                        })));
                    }
                }
                if i.kind == 'f' {
                    ops.push(("data".into(), Box::new(move |xl, dio| {
                        dio.write(xl, ino, 0, &vec![3u8; 6000])?;
                        dio.write(xl, ino, 3 << 20, &vec![4u8; 5000])?;
                        dio.fsync(xl, ino, false)?;
                        dio.truncate(xl, ino, 0)
                    })));
                }
            } else {
                for (n, c, isdir) in i.entries.clone() {
                    let _ = c;
                    ops.push((format!("remove"), Box::new(move |xl, _| if isdir { rmdir(xl, &CFG, ino, &n, now).map(|_| ()) } else { unlink(xl, &CFG, ino, &n, now).map(|_| ()) })));
                }
            }
            for (name, mut f) in ops {
                if xl.is_shutdown() {
                    rep.violations.push(format!("{tag}: log shut down before {name} of inode {ino}"));
                    return;
                }
                if settle(xl).is_err() {
                    rep.violations.push(format!("{tag}: settle failed before {name}"));
                    return;
                }
                let w0 = xl.dev.nwrites;
                let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f(xl, &mut dio)));
                rep.ops += 1;
                match r {
                    Err(_) => {
                        rep.violations.push(format!("{tag}: PANIC in {name} of inode {ino}"));
                        return;
                    }
                    Ok(Ok(())) => {}
                    Ok(Err(e)) => {
                        let en = errno(&e);
                        // damage met after the intents of a chain are committed shuts the log down: EIO
                        if en == 117 || en == 5 && xl.is_shutdown() {
                            *hit = true;
                            let _ = settle(xl);
                            // after a shutdown the earlier transactions of a chain may have gone home: `run` then
                            // checks the damaged block itself
                            if xl.dev.nwrites != w0 && !xl.is_shutdown() {
                                rep.violations.push(format!("{tag}: {name} of inode {ino} failed EUCLEAN but wrote {} sectors", xl.dev.nwrites - w0));
                            }
                            if xl.is_shutdown() {
                                // a dirty transaction that fails shuts the log down (nothing more is written)
                                return;
                            }
                        } else if !matches!(en, 1 | 2 | 13 | 17 | 39 | 61 | 28 | 20 | 21 | 22 | 34 | 7) {
                            rep.violations.push(format!("{tag}: {name} of inode {ino}: unexpected {e:?} (errno {en})"));
                            if xl.is_shutdown() {
                                return;
                            }
                        }
                    }
                }
            }
        }
    }
}

/// Flip one byte of `t`, run the workload, and check that the damaged block never went back valid.
fn run(path: &str, brk: u32, t: &Target, infos: &[Info], rep: &mut Report) {
    let f = File::open(path).unwrap();
    let mut blk = read_sec(&f, t.daddr, t.bb);
    let before = blk.clone();
    let isz = open_sb(&f).inodesize as usize;
    damage(t, &mut blk, isz);
    let pre: Vec<(u64, [u8; 512])> = blk.chunks(512).enumerate().map(|(i, c)| (t.daddr + i as u64, <[u8; 512]>::try_from(c).unwrap())).collect();
    let mut xl = open(f, brk, &pre);
    rep.present.insert(t.kind);
    let tag = format!("{} @{} +{} {:?}", t.kind, t.daddr, t.pos, t.dam);
    let mut hit = false;
    workload(&mut xl, infos, &tag, rep, &mut hit);
    if hit {
        rep.caught.insert(t.kind);
        rep.caught_dam.insert((t.kind, t.dam));
    }
    rep.present_dam.insert((t.kind, t.dam));
    if !xl.is_shutdown() {
        if let Err(e) = settle(&mut xl) {
            rep.violations.push(format!("{tag}: final settle: {e:?}"));
            return;
        }
        let w0 = xl.dev.nwrites;
        match xl.unmount() {
            Ok(()) => {}
            Err(e) if errno(&e) == 117 && xl.dev.nwrites == w0 => {}
            Err(e) => {
                rep.violations.push(format!("{tag}: unmount: {e:?}"));
                return;
            }
        }
    }
    // the damaged byte still in the block, and the block written with a valid checksum = damage taken in
    let mut after = vec![0u8; blk.len()];
    xl.dev.read(t.daddr, &mut after).unwrap();
    let written = t.kind != "none" && pre.iter().any(|(d, s)| xl.dev.ov.get(d).map_or(false, |n| n != s));
    if t.dam != Dam::Flip {
        // the checksum was right all along: taken in = the block (the inode) was changed and written under its wrong header
        let r = if t.kind == "inode" { t.pos - t.pos % isz..t.pos - t.pos % isz + isz } else { 0..blk.len() };
        let (o, n) = field(t.kind, t.dam).unwrap();
        let h = r.start + o..r.start + o + n;
        if after[h.clone()] == blk[h] && after[r.clone()] != blk[r] {
            rep.violations.push(format!("{tag}: the misplaced block was changed and written back"));
        }
        return;
    }
    if written && after[t.pos] == blk[t.pos] && before[t.pos] != after[t.pos] {
        let ok = if t.kind == "inode" {
            let isz = xl.sb.inodesize as usize;
            let o = t.pos - t.pos % isz;
            xfs_core::crc::verify_cksum(&after[o..o + isz], xfs_core::inode::DINODE_CRC_OFF)
        } else {
            replay::crc_off(&after).map_or(false, |o| xfs_core::crc::verify_cksum(&after, o))
        };
        if ok {
            rep.violations.push(format!("{tag}: the damaged block was written back with a valid checksum"));
        }
    }
}

fn campaign(brk: u32, per: usize, dams: &[Dam]) -> Option<Report> {
    let mut rep = Report::default();
    for path in img()? {
        let f = File::open(&path).unwrap();
        let xl = open(File::open(&path).unwrap(), 0, &[]);
        let infos = inodes(&xl);
        assert!(infos.len() > 10, "image holds too few inodes");
        // the undamaged image: the workload must be clean
        let mut ctl = Report::default();
        run(&path, brk, &Target { kind: "none", daddr: 0, bb: 1, pos: 400, dam: Dam::Flip }, &infos, &mut ctl);
        assert!(ctl.violations.is_empty(), "control run: {:?}", ctl.violations);
        let ts = targets(&f, &xl, &infos, per);
        for t in &ts {
            for &dam in dams {
                if dam == Dam::Flip || field(t.kind, dam).is_some() {
                    run(&path, brk, &Target { dam, ..t.clone() }, &infos, &mut rep);
                }
            }
        }
        eprintln!("{path}: targets {}", ts.len());
    }
    eprintln!("kinds {:?}; ops {}; caught {:?}", rep.present, rep.ops, rep.caught);
    Some(rep)
}

#[test]
fn damaged_blocks_are_refused_not_written_back() {
    let Some(rep) = campaign(0, 3, &[Dam::Flip]) else { return };
    assert!(rep.violations.is_empty(), "{} violations: {:#?}", rep.violations.len(), &rep.violations[..rep.violations.len().min(20)]);
    // a remote symlink target is never read by the writer (readlink is the reader's, its blocks are only freed here)
    for k in rep.present.iter().filter(|k| **k != "symlink") {
        assert!(rep.caught.contains(k), "no operation read a damaged {k} block (present: {:?}, caught: {:?})", rep.present, rep.caught);
    }
    for must in ["agf", "agi", "agfl", "inode", "bnobt", "cntbt", "inobt", "dirdata", "attrleaf"] {
        assert!(rep.present.contains(must), "the image holds no {must} block");
    }
}

/// The old behaviour (reads unverified) is caught: damage written back valid, or a block type no operation refuses.
#[test]
fn old_behaviour_is_caught() {
    let Some(rep) = campaign(WR_BREAK_NOREADVERIFY, 3, &[Dam::Flip]) else { return };
    let missed: Vec<_> = rep.present.iter().filter(|k| !rep.caught.contains(*k)).collect();
    eprintln!("old behaviour: {} violations, block types never refused: {:?}", rep.violations.len(), missed);
    let laundered = rep.violations.iter().filter(|v| v.contains("valid checksum")).count();
    eprintln!("old behaviour: {laundered} blocks written back with a valid checksum");
    assert!(laundered > 0, "laundering not detected with the verification off");
    assert!(!missed.is_empty());
}

/// A block whose checksum is right but whose header says it is not this block of this filesystem, or that carries an LSN
/// the log has not reached: refused as well.
#[test]
fn misplaced_blocks_with_a_valid_checksum_are_refused() {
    let Some(rep) = campaign(0, 1, &FIELDS) else { return };
    assert!(rep.violations.is_empty(), "{} violations: {:#?}", rep.violations.len(), &rep.violations[..rep.violations.len().min(20)]);
    let missed: Vec<_> = rep.present_dam.difference(&rep.caught_dam).filter(|(k, _)| *k != "symlink").collect();
    assert!(missed.is_empty(), "never refused: {missed:?}");
}

/// The image whose name contains `part`.
fn pick(part: &str) -> Option<String> {
    let v = img()?;
    let p = v.into_iter().find(|p| p.contains(part));
    if p.is_none() {
        eprintln!("SKIP: no {part} image in XFS_SAFE_IMG");
    }
    p
}

fn cluster_on_device(xl: &XLog<SimDev>, ino: u64) -> Vec<u8> {
    let (d, len, _) = xl.inode_cluster(ino);
    let mut b = vec![0u8; len as usize * 512];
    xl.dev.read(d, &mut b).unwrap();
    b
}

/// The high half of the uid of a cluster's first inode sits where a directory leaf block keeps its magic: the cluster is
/// not such a block, neither when it is read nor when it goes home with a changed unlinked pointer (an LSN and a block
/// checksum written into it overwrite the inode's gid, size and times).
#[test]
fn an_inode_cluster_is_never_taken_for_a_directory_block() {
    let Some(p) = pick("safe2") else { return };
    let mut xl = open(File::open(&p).unwrap(), 0, &[]);
    let dir = dir_lookup(&xl, xl.sb.rootino, b"u").unwrap().unwrap().ino;
    let d = Dir::load(&xl, dir).unwrap();
    let isz = xl.sb.inodesize as u64;
    let mut n = 0;
    for e in d.list(&xl).unwrap().into_iter().filter(|e| e.name.starts_with(b"f")) {
        let before = cluster_on_device(&xl, e.ino);
        if be16(&before, 8) != 0x3df1 || xl.inode_cluster(e.ino).2 as u64 != isz {
            continue; // the second inode of a cluster whose first has the uid
        }
        n += 1;
        // unlinked while open: the pointer goes into the cluster buffer, which is logged and pushed home
        unlink(&mut xl, &CFG, dir, &e.name, nowk(1)).expect("unlink");
        settle(&mut xl).expect("settle");
        let after = cluster_on_device(&xl, e.ino);
        assert_eq!(before[..isz as usize], after[..isz as usize], "the first inode of the cluster changed");
        release(&mut xl, &CFG, e.ino).expect("release");
        settle(&mut xl).expect("settle");
        assert_eq!(before[..isz as usize], cluster_on_device(&xl, e.ino)[..isz as usize]);
    }
    assert!(n > 2, "no cluster with such a uid");
    xl.unmount().unwrap();
}

/// An inode unlinked, logged, and changed again before the push: the cluster buffer goes home without the inode. What is on
/// the device must verify (the cluster is read again when the cache dropped it).
#[test]
fn a_cluster_pushed_without_its_inode_verifies() {
    let Some(p) = pick("safe2") else { return };
    let mut xl = open(File::open(&p).unwrap(), 0, &[]);
    let dir = dir_lookup(&xl, xl.sb.rootino, b"u").unwrap().unwrap().ino;
    let ino = dir_lookup(&xl, dir, b"f100").unwrap().unwrap().ino;
    // a second inode of the same unlinked bucket, so that the pointer of the first is not the end of the list
    let ents = Dir::load(&xl, dir).unwrap().list(&xl).unwrap();
    let two = ents.into_iter().find(|e| e.ino != ino && e.ino % 64 == ino % 64 && e.name.starts_with(b"f")).unwrap();
    unlink(&mut xl, &CFG, dir, &two.name, nowk(1)).unwrap();
    unlink(&mut xl, &CFG, dir, b"f100", nowk(1)).unwrap();
    assert_ne!(xl.inode_next_unlinked(ino).unwrap(), u32::MAX);
    xl.log_force().unwrap();
    setattr(&mut xl, &CFG, ino, &SetAttr { mode: Some(0o600), ..Default::default() }, nowk(2)).unwrap();
    let w = xl.dev.nwrites;
    xl.ail_push_all().unwrap();
    assert!(xl.dev.nwrites > w);
    let isz = xl.sb.inodesize as usize;
    for (i, c) in cluster_on_device(&xl, ino).chunks(isz).enumerate() {
        assert!(xfs_core::crc::verify_cksum(c, xfs_core::inode::DINODE_CRC_OFF), "slot {i} went home with a bad checksum");
    }
    release(&mut xl, &CFG, ino).unwrap();
    release(&mut xl, &CFG, two.ino).unwrap();
    xl.unmount().unwrap();
}

/// One damaged inode: its neighbours in the cluster stay usable, and it goes home as damaged as it was.
#[test]
fn a_damaged_inode_does_not_take_its_neighbours() {
    let Some(p) = pick("safe2") else { return };
    let f = File::open(&p).unwrap();
    let xl = open(File::open(&p).unwrap(), 0, &[]);
    let dir = dir_lookup(&xl, xl.sb.rootino, b"u").unwrap().unwrap().ino;
    let (a, b) = (dir_lookup(&xl, dir, b"f100").unwrap().unwrap().ino, dir_lookup(&xl, dir, b"f101").unwrap().unwrap().ino);
    let (d, len, off) = xl.inode_cluster(a);
    assert_eq!(xl.inode_cluster(b).0, d);
    let mut blk = read_sec(&f, d, len);
    blk[off as usize + 130] ^= 0xff;
    let pre: Vec<(u64, [u8; 512])> = blk.chunks(512).enumerate().map(|(i, c)| (d + i as u64, c.try_into().unwrap())).collect();
    let mut xl = open(f, 0, &pre);
    let at = |m| SetAttr { mode: Some(m), ..Default::default() };
    assert_eq!(errno(&setattr(&mut xl, &CFG, a, &at(0o600), nowk(1)).unwrap_err()), 117);
    assert!(!xl.is_shutdown());
    setattr(&mut xl, &CFG, b, &at(0o600), nowk(1)).unwrap();
    xl.unmount().unwrap();
    let isz = xl.sb.inodesize as usize;
    let now = cluster_on_device(&xl, a);
    assert_eq!(now[off as usize..off as usize + isz], blk[off as usize..off as usize + isz]);
}

/// A dead block that does not verify is no error for whoever takes it into use, but its bytes never enter the cache.
#[test]
fn a_dead_block_enters_the_cache_as_zeros() {
    let Some(p) = pick("safe2") else { return };
    let sb = open_sb(&File::open(&p).unwrap());
    let d = sb.agb_daddr(1, sb.ag_blocks(1) - 10);
    let pre: Vec<(u64, [u8; 512])> = (0..8).map(|i| (d + i, [0xa5u8; 512])).collect();
    let mut xl = open(File::open(&p).unwrap(), 0, &pre);
    let mut tp = xl.trans_alloc(4096).unwrap();
    assert!(xl.buf_get_new(&mut tp, d, 8, BLFT_BTREE).unwrap().iter().all(|b| *b == 0));
}
