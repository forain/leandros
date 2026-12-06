//! xlog dump IMG        -- transactions and items, like `xfs_logprint -t` (summary lines)
//! xlog cmp IMG REF     -- in-memory replay of IMG vs every touched sector of REF (the image
//!                         after Linux mounted and replayed a copy); exit 1 on any difference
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
    let (mut bad, mut ok) = (0, 0);
    for (sec, ours) in &rec.sectors {
        let mut theirs = [0u8; 512];
        rf.read(*sec, &mut theirs).unwrap();
        // -x: Linux's unlinked-inode recovery rewrites AG headers, AG btrees and inodes; those
        // sectors are not compared (they are owned by the intent-recovery lane).
        let mut blk = [0u8; 8];
        let _ = rf.read(*sec & !7, &mut blk);
        let m = u32::from_be_bytes([blk[0], blk[1], blk[2], blk[3]]);
        let ag_meta = matches!(&m.to_be_bytes(), b"XAGF" | b"XAGI" | b"XAFL" | b"AB3B" | b"AB3C" | b"IAB3" | b"FIB3" | b"RMB3" | b"R3FC" | b"XFSB")
            || (blk[0] == b'I' && blk[1] == b'N');
        if theirs == **ours || (lenient && ag_meta) {
            ok += 1;
        } else {
            bad += 1;
            let diffs: Vec<usize> = (0..512).filter(|i| theirs[*i] != ours[*i]).collect();
            if verbose || bad <= 3 {
                let mut hdr = [0u8; 4096];
                // report sector, magic of the block start (best effort) and first differing offsets
                let _ = rf.read(*sec & !7, &mut hdr);
                println!("DIFF sector {sec:#x} (block {:#x}) magic {:02x?} ndiff {} first {:?}", sec / 8, &hdr[..4], diffs.len(), &diffs[..diffs.len().min(12)]);
                if verbose {
                    for i in diffs.iter().take(6) {
                        println!("    +{i}: ours {:02x} theirs {:02x}", ours[*i], theirs[*i]);
                    }
                }
            }
        }
    }
    println!(
        "RESULT sectors {} match {} diff {} pending_intents {} unlinked {} clean {} headcycle {} {:?}",
        rec.sectors.len(), ok, bad, rec.pending.len(), unl, rec.clean, rec.head.cycle, rec.stats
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
