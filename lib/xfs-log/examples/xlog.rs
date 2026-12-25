//! xlog dump IMG        -- transactions and items, like `xfs_logprint -t` (summary lines)
//! xlog cmp IMG REF     -- in-memory replay of IMG vs every touched sector of REF (the image
//!                         after Linux mounted and replayed a copy); exit 1 on any difference
//! xlog pptrs IMG PPTRS -- parent pointers of the paths listed in PPTRS (oracle.sh output of Linux's
//!                         replayed copy: `path TAB parent-ino:gen:name`) as read from OUR in-memory
//!                         replay of IMG; every path must list exactly the oracle's pointers
//! xlog craft IMG forkoff|icreate|blf -- overwrite the log of an own test image with ONE crafted
//!                         dirty record (the hostile logs of the xfsint review); `refuses` must say so
//! xlog sha IMG         -- (helper) nothing is ever written to IMG
use std::fs::File;
use std::os::unix::fs::FileExt;
use xfs_core::sb::Superblock;
use xfs_log::*;

struct FileDev(File);
impl BlockDev for FileDev {
    fn read(&self, daddr: u64, buf: &mut [u8]) -> Result<()> {
        // Short reads at EOF read as zeros (sparse images).
        let mut done = 0;
        while done < buf.len() {
            match self.0.read_at(&mut buf[done..], daddr * 512 + done as u64) {
                Ok(0) => {
                    buf[done..].fill(0);
                    break;
                }
                Ok(n) => done += n,
                Err(_) => return Err(LogError::Io),
            }
        }
        Ok(())
    }
}

fn open(p: &str) -> (FileDev, Superblock) {
    let d = FileDev(File::open(p).expect("open"));
    let mut b = vec![0u8; 4096];
    d.read(0, &mut b).unwrap();
    let (sb, _) = Superblock::open(&b).expect("superblock");
    (d, sb)
}

fn main() {
    let a: Vec<String> = std::env::args().collect();
    match a.get(1).map(String::as_str) {
        Some("dump") => dump(&a[2]),
        Some("refuses") => std::process::exit(match recover_err(&a[2]) {
            Some(e) => {
                println!("REFUSED {e}");
                0
            }
            None => 1,
        }),
        Some("tear") => tear(&a[2], &a[3], a.get(4).map_or(1, |k| k.parse().unwrap())),
        Some("ops") => ops_dump(&a[2], 99),
        Some("craft") => craft(&a[2], &a[3]),
        Some("pptrs") => std::process::exit(pptrs(&a[2], &a[3])),
        Some("cmp") => std::process::exit(cmp(&a[2], &a[3], a[4..].iter().any(|x| x == "-v"), a[4..].iter().any(|x| x == "-x"))),
        _ => eprintln!("usage: xlog dump IMG | xlog cmp IMG REF [-v]"),
    }
}

fn dump(p: &str) {
    let (d, sb) = open(p);
    let log = Log::new(&d, &sb).unwrap();
    let loc = log.locate().unwrap();
    println!(
        "head {},{} tail {},{} state {} unmounted {}",
        loc.head.cycle, loc.head.blk, loc.tail.cycle, loc.tail.blk,
        if loc.is_clean() { "CLEAN" } else { "DIRTY" }, loc.unmounted
    );
    let recs = log.records(&loc).unwrap();
    for r in &recs {
        println!("REC cycle {} blk {} lsn {:#x} len {} ops {}", r.hdr.cycle, r.blk, r.hdr.lsn, r.hdr.len, r.hdr.num_logops);
    }
    for t in transactions(&recs).unwrap() {
        let items = parse_items(&t.regions).unwrap();
        let mut c = std::collections::BTreeMap::new();
        for i in &items {
            *c.entry(i.ty()).or_insert(0u32) += 1;
        }
        println!("TRANS tid {:#x} type {} #items {} parsed {} {:?}", t.tid, t.ttype, t.num_items, items.len(), c.iter().map(|(k, v)| format!("{k:#x}:{v}")).collect::<Vec<_>>());
        for i in &items {
            match i {
                Item::Buf(b) => println!("  BUF blkno {:#x} len {} flags {:#x} map {:x?}", b.blkno, b.len, b.flags, b.map),
                Item::Inode(n) => println!("  INODE ino {:#x} fields {:#x} dsize {} asize {}", n.ino, n.fields, n.dsize, n.asize),
                Item::Icreate(c) => println!("  ICR {:?}", c),
                Item::Intent { ty, id, regions } => println!("  INTENT {ty:#x} id {id:#x} regions {}", regions.len()),
                Item::Done { ty, id } => println!("  DONE {ty:#x} id {id:#x}"),
            }
        }
    }
}

/// Byte ranges of an inode fork that carry meaning (the rest is padding whose content is not
/// defined: Linux leaves stale bytes where a replayed inode shrank, we write zeros).
fn fork_used(fmt: u8, fk: &[u8], nextents: u64, size: u64, attr: bool) -> Vec<(usize, usize)> {
    use xfs_core::inode::*;
    let n = fk.len();
    match fmt {
        FMT_DEV => vec![(0, 4.min(n))],
        FMT_UUID => vec![(0, 16.min(n))],
        FMT_LOCAL => {
            // data fork: di_size bytes; attribute fork: the short-form header's total size
            let len = if attr { u16::from_be_bytes([fk[0], fk[1]]) as u64 } else { size };
            vec![(0, (len as usize).min(n))]
        }
        FMT_EXTENTS => vec![(0, ((nextents as usize).saturating_mul(16)).min(n))],
        FMT_BTREE if n >= 4 => {
            let nr = u16::from_be_bytes([fk[2], fk[3]]) as usize;
            let maxr = (n - 4) / 16;
            vec![(0, (4 + nr * 8).min(n)), ((4 + maxr * 8).min(n), (4 + maxr * 8 + nr * 8).min(n))]
        }
        _ => vec![(0, n)],
    }
}

/// Field-aware equality of two 512-byte inodes: the core minus the CRC, and the bytes of each
/// fork that its format and counts make meaningful. Anything else (unused fork bytes) may differ.
fn inode_equiv(sb: &Superblock, ours: &[u8], theirs: &[u8]) -> bool {
    use xfs_core::inode::*;
    use xfs_core::util::{be16, be32, be64};
    let isz = sb.inodesize as usize;
    if isz != 512 || ours.len() != 512 || theirs.len() != 512 || be16(ours, 0) != DINODE_MAGIC || be16(theirs, 0) != DINODE_MAGIC {
        return false;
    }
    let crc = DINODE_CRC_OFF..DINODE_CRC_OFF + 4;
    for i in 0..DINODE_CORE_SIZE {
        if !crc.contains(&i) && ours[i] != theirs[i] {
            return false;
        }
    }
    let forkoff = theirs[82] as usize;
    let dend = if forkoff != 0 { DINODE_CORE_SIZE + forkoff * 8 } else { isz };
    if dend > isz {
        return false;
    }
    let flags2 = be64(theirs, 120);
    let nr64 = flags2 & DIFLAG2_NREXT64 != 0;
    let nextents = if nr64 { be64(theirs, 24) } else { be32(theirs, 76) as u64 };
    let anextents = if nr64 { be32(theirs, 76) as u64 } else { be16(theirs, 80) as u64 };
    let size = be64(theirs, 56);
    let same = |lo: usize, ranges: Vec<(usize, usize)>| ranges.iter().all(|(a, b)| ours[lo + a..lo + b] == theirs[lo + a..lo + b]);
    let d = fork_used(theirs[5], &theirs[DINODE_CORE_SIZE..dend], nextents, size, false);
    if !same(DINODE_CORE_SIZE, d) {
        return false;
    }
    if forkoff != 0 {
        let a = fork_used(theirs[83], &theirs[dend..isz], anextents, 0, true);
        if !same(dend, a) {
            return false;
        }
    }
    true
}

/// True when a refcount btree leaf of the recovered image holds a CoW staging record (start block
/// with the high bit set): Linux frees those at every mount of a reflink filesystem. Scans the
/// whole data device through the overlay for leaf blocks ("R3FC", level 0); a stale freed block
/// can only make this true, which at worst allows -x on an image that did not need it.
fn cow_staging(d: &FileDev, rec: &Recovered, sb: &Superblock) -> bool {
    let bpb = sb.blocksize as usize / 512;
    let total = sb.dblocks * bpb as u64;
    let step = 2048u64;
    let mut buf = vec![0u8; step as usize * 512];
    let mut s0 = 0u64;
    while s0 < total {
        let n = step.min(total - s0) as usize;
        if rec.read(d, s0, &mut buf[..n * 512]).is_err() {
            return false;
        }
        for blk in buf[..n * 512].chunks(sb.blocksize as usize) {
            if blk.len() == sb.blocksize as usize && &blk[0..4] == b"R3FC" && u16::from_be_bytes([blk[4], blk[5]]) == 0 {
                let nr = u16::from_be_bytes([blk[6], blk[7]]) as usize;
                for k in 0..nr.min((blk.len() - 56) / 12) {
                    let o = 56 + 12 * k;
                    if blk[o] & 0x80 != 0 {
                        return true;
                    }
                }
            }
        }
        s0 += n as u64;
    }
    false
}

fn cmp(p: &str, r: &str, verbose: bool, lenient: bool) -> i32 {
    let (d, sb) = open(p);
    let (rf, _) = open(r);
    let rec = match recover(&d, &sb) {
        Ok(x) => x,
        Err(e) => {
            println!("RECOVER-ERR {e:?}");
            return 2;
        }
    };
    let unl = rec.unlinked_buckets(&d, &sb).unwrap_or(99);
    // -x ignores the AG headers, AG btrees and inode sectors. Linux rewrites those only when the
    // mount does more than replay the log: it frees unlinked inodes (AGI buckets), finishes
    // intents (EFI/RUI/CUI/BUI/XMI/ATTRI) or frees CoW staging extents left in the refcount btree
    // (every mount of a reflink filesystem does). Without one of them the flag is refused.
    let cow = cow_staging(&d, &rec, &sb);
    if lenient && unl == 0 && rec.pending.is_empty() && !cow {
        println!("RESULT -x not justified: no unlinked inodes, no pending intents, no CoW staging records (strict comparison required)");
        return 4;
    }
    let (mut bad, mut ok, mut exempt, mut omit) = (0, 0, 0, 0);
    // sectors per block: the block of a sector starts at a multiple of it (not always 8: 1 KiB blocks have 2)
    let bpb = sb.blocksize as u64 / 512;
    let sb_sector = |sec: u64| (0..sb.agcount).any(|ag| sb.agb_daddr(ag, 0) == sec);
    let class = |sec: u64| -> bool {
        // Block-start magic of the sector's block in Linux's result (best effort).
        let mut blk = [0u8; 8];
        let _ = rf.read(sec - sec % bpb, &mut blk);
        let m = u32::from_be_bytes([blk[0], blk[1], blk[2], blk[3]]);
        // the AGF, AGI and AGFL sectors sit behind the superblock sector of each AG, whatever block
        // magic the block starts with
        let ag_hdr = (0..sb.agcount).any(|ag| {
            let b0 = sb.agb_daddr(ag, 0);
            sec > b0 && sec <= b0 + 3
        });
        ag_hdr
            || matches!(&m.to_be_bytes(), b"XAGF" | b"XAGI" | b"XAFL" | b"AB3B" | b"AB3C" | b"IAB3" | b"FIB3" | b"RMB3" | b"R3FC")
            || (blk[0] == b'I' && blk[1] == b'N')
    };
    for (sec, ours) in &rec.sectors {
        let mut theirs = [0u8; 512];
        rf.read(*sec, &mut theirs).unwrap();
        if theirs == **ours || inode_equiv(&sb, &ours[..], &theirs) {
            ok += 1;
        } else if lenient && (class(*sec) || sb_sector(*sec)) {
            exempt += 1;
        } else {
            bad += 1;
            let diffs: Vec<usize> = (0..512).filter(|i| theirs[*i] != ours[*i]).collect();
            if verbose || bad <= 3 {
                let mut hdr = [0u8; 4096];
                // report sector, magic of the block start (best effort) and first differing offsets
                let _ = rf.read(*sec - *sec % bpb, &mut hdr);
                println!("DIFF sector {sec:#x} (block {:#x}) magic {:02x?} ndiff {} first {:?}", sec / bpb, &hdr[..4], diffs.len(), &diffs[..diffs.len().min(12)]);
                if verbose {
                    for i in diffs.iter().take(6) {
                        println!("    +{i}: ours {:02x} theirs {:02x}", ours[*i], theirs[*i]);
                    }
                }
            }
        }
    }
    // The other direction: every sector Linux changed (REF vs the original IMG) that we did not
    // replay is an omission, except the documented post-replay rewrites: the log itself (Linux
    // writes an unmount record), the superblock copies (counters, LSN, CRC), and with -x the
    // classes above.
    let log = Log::new(&d, &sb).unwrap();
    let (ls, le) = (log.start, log.start + log.blocks as u64);
    let total = sb.dblocks * (sb.blocksize as u64 / 512);
    let chunk = 2048u64; // sectors per read: 1 MiB
    let (mut a, mut b) = (vec![0u8; chunk as usize * 512], vec![0u8; chunk as usize * 512]);
    let mut s0 = 0u64;
    while s0 < total {
        let n = chunk.min(total - s0) as usize;
        d.read(s0, &mut a[..n * 512]).unwrap();
        rf.read(s0, &mut b[..n * 512]).unwrap();
        if a[..n * 512] != b[..n * 512] {
            for i in 0..n {
                if a[i * 512..(i + 1) * 512] == b[i * 512..(i + 1) * 512] {
                    continue;
                }
                let sec = s0 + i as u64;
                if rec.sectors.contains_key(&sec) {
                    continue; // compared above
                }
                if (sec >= ls && sec < le) || sb_sector(sec) {
                    exempt += 1;
                } else if lenient && class(sec) {
                    exempt += 1;
                } else {
                    omit += 1;
                    bad += 1;
                    if verbose || omit <= 3 {
                        println!("OMIT sector {sec:#x} (block {:#x}) magic {:02x?} changed by Linux, not replayed by us", sec / bpb, &b[i * 512..i * 512 + 4]);
                    }
                }
            }
        }
        s0 += n as u64;
    }
    println!(
        "RESULT sectors {} match {} diff {} omit {} exempt {} pending_intents {} unlinked {} clean {} headcycle {} {:?}",
        rec.sectors.len(), ok, bad, omit, exempt, rec.pending.len(), unl, rec.clean, rec.head.cycle, rec.stats
    );
    (bad != 0) as i32
}

#[allow(dead_code)]
pub fn ops_dump(p: &str, n: usize) {
    let (d, sb) = open(p);
    let log = Log::new(&d, &sb).unwrap();
    let loc = log.locate().unwrap();
    let recs = log.records(&loc).unwrap();
    for r in recs.iter().take(n) {
        for (i, o) in ops(&r.data).take(r.hdr.num_logops as usize).enumerate() {
            let o = o.unwrap();
            println!("rec {} op {} tid {:#x} len {} client {} flags {:#x} first {:02x?}", r.blk, i, o.tid, o.len, o.client, o.flags, &o.data[..o.data.len().min(8)]);
        }
    }
}

/// xlog tear IMG zero K | flip: damage the newest record of an own test image (a torn write):
/// zero its last K blocks, or flip one body byte. The image is modified in place.
fn tear(p: &str, how: &str, k: u32) {
    let (d, sb) = open(p);
    let log = Log::new(&d, &sb).unwrap();
    let loc = log.locate().unwrap();
    let last = match &loc.last {
        Some(l) => l.clone(),
        None => return println!("tear: empty log"),
    };
    let w = std::fs::OpenOptions::new().write(true).open(p).unwrap();
    match how {
        "zero" => {
            let n = k.min(last.total_bb - 1).max(1);
            let start = (last.blk + last.total_bb - n) % log.blocks;
            for i in 0..n {
                w.write_all_at(&[0u8; 512], (log.start + ((start + i) % log.blocks) as u64) * 512).unwrap();
            }
        }
        _ => {
            let at = (last.blk + last.hdr.hdr_bb()) % log.blocks;
            let off = (log.start + at as u64) * 512 + 100;
            let mut b = [0u8; 1];
            d.0.read_at(&mut b, off).unwrap();
            b[0] ^= 0x5a;
            w.write_all_at(&b, off).unwrap();
        }
    }
    println!("tear: {how} on record at blk {}", last.blk);
}

/// Our verdict on an image Linux refuses to mount: Some(error text) when recovery refuses too.
fn recover_err(p: &str) -> Option<String> {
    let (d, sb) = open(p);
    match recover(&d, &sb) {
        Err(e) => Some(format!("{e:?}")),
        Ok(_) => None,
    }
}

struct OvDev<'a> {
    rec: &'a Recovered,
    d: &'a FileDev,
}
impl xfs_core::read::BlockDev for OvDev<'_> {
    fn read(&self, daddr: u64, buf: &mut [u8]) -> xfs_core::error::Result<()> {
        self.rec.read(self.d, daddr, buf).map_err(|_| xfs_core::Error::BadField("device read"))
    }
}

/// Parent pointers of the oracle's paths as our recovered view shows them; 0 = all equal.
fn pptrs(p: &str, oracle: &str) -> i32 {
    use std::collections::BTreeMap;
    let (d, sb) = open(p);
    let rec = match recover(&d, &sb) {
        Ok(x) => x,
        Err(e) => {
            println!("RECOVER-ERR {e:?}");
            return 2;
        }
    };
    let fs = match xfs_core::read::Fs::open(OvDev { rec: &rec, d: &d }) {
        Ok(f) => f,
        Err(e) => {
            println!("PPTRS-ERR open {e:?}");
            return 2;
        }
    };
    let mut want: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for l in std::fs::read_to_string(oracle).expect("oracle pptrs").lines() {
        if let Some((path, v)) = l.split_once('\t') {
            want.entry(path.to_string()).or_default().push(v.to_string());
        }
    }
    let (mut bad, mut n) = (0, 0usize);
    for (path, w) in &want {
        let mut got: Vec<String> = Vec::new();
        let r = (|| -> xfs_core::error::Result<()> {
            let mut ip = fs.iget(fs.sb.rootino)?;
            for c in path.split('/').filter(|c| !c.is_empty() && *c != ".") {
                let e = fs.lookup(&ip, c.as_bytes())?.ok_or(xfs_core::Error::BadField("no such path"))?;
                ip = fs.iget(e.ino)?;
            }
            for pp in fs.parent_pointers(&ip)? {
                got.push(format!("{}:{}:{}", pp.parent, pp.gen, String::from_utf8_lossy(&pp.name)));
            }
            Ok(())
        })();
        got.sort();
        let mut w = w.clone();
        w.sort();
        if r.is_err() || got != w {
            bad += 1;
            if bad <= 5 {
                println!("PPTR-DIFF {path}: ours {:?} {:?} oracle {:?}", got, r.err(), w);
            }
        }
        n += w.len();
    }
    println!("PPTRS paths {} pointers {} diff {}", want.len(), n, bad);
    (bad != 0) as i32
}

/// One log operation: (tid, flags, bytes).
type COp = (u32, u8, Vec<u8>);

/// Encode `ops` as the only record of the log, at block 0, cycle `cyc` (a lap no real log of the
/// test image has reached), CRC and cycle words as the book describes them.
fn craft_record(uuid: [u8; 16], cyc: u32, ops: &[COp]) -> Vec<u8> {
    let mut pl = Vec::new();
    for (tid, flags, data) in ops {
        pl.extend_from_slice(&tid.to_be_bytes());
        pl.extend_from_slice(&(data.len() as u32).to_be_bytes());
        pl.extend_from_slice(&[0x69, *flags, 0, 0]);
        pl.extend_from_slice(data);
    }
    let len = ((pl.len() + 7) & !7).max(8);
    pl.resize(len, 0);
    let nbb = (pl.len() + 511) / 512;
    pl.resize(nbb * 512, 0);
    assert!(nbb <= 64, "crafted record too big");
    let mut hdr = vec![0u8; 512];
    let put = |b: &mut Vec<u8>, o: usize, v: u32| b[o..o + 4].copy_from_slice(&v.to_be_bytes());
    put(&mut hdr, 0, 0xfeed_babe);
    put(&mut hdr, 4, cyc);
    put(&mut hdr, 8, 2);
    put(&mut hdr, 12, len as u32);
    let lsn = (cyc as u64) << 32;
    hdr[16..24].copy_from_slice(&lsn.to_be_bytes());
    hdr[24..32].copy_from_slice(&lsn.to_be_bytes());
    put(&mut hdr, 40, ops.len() as u32);
    put(&mut hdr, 300, 1);
    hdr[304..320].copy_from_slice(&uuid);
    put(&mut hdr, 320, 32768);
    let mut stamped = pl.clone();
    for i in 0..nbb {
        let w = [pl[i * 512], pl[i * 512 + 1], pl[i * 512 + 2], pl[i * 512 + 3]];
        hdr[44 + 4 * i..48 + 4 * i].copy_from_slice(&w);
        stamped[i * 512..i * 512 + 4].copy_from_slice(&cyc.to_be_bytes());
    }
    let mut cov = hdr[..328.min(512)].to_vec();
    cov.extend_from_slice(&stamped[..len]);
    let c = xfs_core::crc::cksum(&cov, 32);
    hdr[32..36].copy_from_slice(&c.to_le_bytes());
    hdr.extend_from_slice(&stamped);
    hdr
}

fn craft(p: &str, kind: &str) {
    let (d, sb) = open(p);
    let log = Log::new(&d, &sb).unwrap();
    let tid = 0x77u32;
    let le16 = |v: &mut Vec<u8>, x: u16| v.extend_from_slice(&x.to_le_bytes());
    let le32 = |v: &mut Vec<u8>, x: u32| v.extend_from_slice(&x.to_le_bytes());
    let mut items: Vec<COp> = Vec::new();
    match kind {
        "forkoff" => {
            let (ag, agbno, off) = xfs_core::inode::inode_location(&sb, sb.rootino);
            let mut f = Vec::new();
            le16(&mut f, LI_INODE);
            le16(&mut f, 3);
            le32(&mut f, ILOG_CORE | ILOG_DDATA);
            f.extend_from_slice(&[0u8; 8]);
            f.extend_from_slice(&sb.rootino.to_le_bytes());
            f.extend_from_slice(&[0u8; 16]);
            f.extend_from_slice(&sb.agb_daddr(ag, agbno).to_le_bytes());
            le32(&mut f, 8);
            le32(&mut f, off as u32);
            let mut core = vec![0u8; 176];
            core[0..2].copy_from_slice(&0x494eu16.to_le_bytes());
            core[4] = 3;
            core[82] = 255;
            items.push((tid, 0, f));
            items.push((tid, 0, core));
            items.push((tid, 0, vec![0x42; 1000]));
        }
        "icreate" => {
            let mut f = Vec::new();
            le16(&mut f, LI_ICREATE);
            le16(&mut f, 1);
            for v in [0u32, 0, 0, sb.inodesize as u32, 1 << 20, 1] {
                f.extend_from_slice(&v.to_be_bytes());
            }
            items.push((tid, 0, f));
        }
        "blf" => {
            let d0 = sb.agb_daddr(sb.agcount - 1, sb.agblocks / 2);
            for k in 0..6u64 {
                let mut f = Vec::new();
                le16(&mut f, LI_BUF);
                le16(&mut f, 2);
                le16(&mut f, 0);
                le16(&mut f, 65535);
                f.extend_from_slice(&(d0 + 8 * k).to_le_bytes());
                le32(&mut f, 1);
                le32(&mut f, 1);
                items.push((tid, 0, f));
                items.push((tid, 0, vec![0x5a; 128]));
            }
        }
        _ => panic!("craft: kind must be forkoff|icreate|blf"),
    }
    let mut tr = Vec::new();
    tr.extend_from_slice(&0x5452_414eu32.to_le_bytes());
    tr.extend_from_slice(&40u32.to_le_bytes());
    tr.extend_from_slice(&tid.to_le_bytes());
    tr.extend_from_slice(&(items.len() as u32).to_le_bytes());
    let mut ops: Vec<COp> = vec![(tid, 0x01, vec![]), (tid, 0, tr)];
    ops.extend(items);
    ops.push((tid, 0x02, vec![]));
    let rec = craft_record(sb.block_uuid(), 1000, &ops);
    let w = std::fs::OpenOptions::new().write(true).open(p).unwrap();
    // wipe the old log (a clean unmount record of another lap would otherwise be the head)
    let zero = vec![0u8; 1 << 20];
    let total = log.blocks as u64 * 512;
    let mut o = 0u64;
    while o < total {
        let n = (total - o).min(zero.len() as u64) as usize;
        w.write_all_at(&zero[..n], log.start * 512 + o).unwrap();
        o += n as u64;
    }
    w.write_all_at(&rec, log.start * 512).unwrap();
    println!("crafted {kind}: record of {} blocks at log block 0", rec.len() / 512);
}
