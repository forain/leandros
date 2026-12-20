//! Lane xfslogstream: the log writer builds its records one at a time in a single buffer; the bytes it writes must be
//! the bytes the old whole-checkpoint writer wrote (a record that differs by one byte is not a record Linux replays).
//!
//! The oracle below is the OLD writer (`pack` over the whole op stream, a fresh record buffer and a joined buffer for
//! the CRC), copied from lane xfslogsafe. A mixed workload runs on a simulated device; every log record it wrote is
//! decoded back into the logical op stream of its checkpoint (cycle words restored, continuation fragments joined),
//! the oracle packs and renders that stream again, and the result must equal the journal byte for byte, header and
//! CRC included. This holds for several record sizes (one record per checkpoint, many records per checkpoint).
//!
//! The journal of the whole run (log records and home writes, in order) is also hashed: LOGBYTES_PRINT=1 prints the
//! hash per configuration, so a base build and a lane build can be compared on the same image (see the lane report).
//! Needs XFS_SAFE_IMG (first path); nothing is written to it.
use std::fs::File;
use xfs_core::crc::cksum;
use xfs_log::ops_data::DataIo;
use xfs_log::ops_ns::*;
use xfs_log::ops_ns::{mkdir, rename, unlink};
use xfs_log::*;

mod common;
use common::nsmodel::*;
use common::sim::*;

const NOW: (i64, u32) = (1_700_000_000, 5);
const BBS: usize = 512;
const HDR_CRC_LEN: usize = 328;
const CRC_OFF: usize = 32;
const ICLOG: usize = 32768;
const UNSPLIT: usize = 512;

// ---- the old writer (oracle) ----

fn put_op(out: &mut Vec<u8>, tid: u32, len: u32, client: u8, flags: u8) {
    out.extend_from_slice(&tid.to_be_bytes());
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(&[client, flags, 0, 0]);
}

fn old_pack(ops: &[(u32, u8, u8, Vec<u8>)], cap: usize) -> Vec<(Vec<u8>, u32)> {
    let mut recs: Vec<(Vec<u8>, u32)> = Vec::new();
    let mut cur: Vec<u8> = Vec::new();
    let mut n = 0u32;
    for (tid, client, flags, data) in ops {
        let (tid, client, flags) = (*tid, *client, *flags);
        let mut rest: &[u8] = data;
        let mut first = true;
        loop {
            let room = cap - cur.len();
            if room < OP_HDR_LEN + 1 && !(rest.is_empty() && room >= OP_HDR_LEN) {
                recs.push((std::mem::take(&mut cur), n));
                n = 0;
                continue;
            }
            let avail = room - OP_HDR_LEN;
            let was = if first { 0 } else { OP_WAS_CONT };
            if rest.len() <= avail {
                put_op(&mut cur, tid, rest.len() as u32, client, flags | was);
                cur.extend_from_slice(rest);
                n += 1;
                break;
            }
            if first && (data.len() <= UNSPLIT || avail < 32) && !cur.is_empty() {
                recs.push((std::mem::take(&mut cur), n));
                n = 0;
                continue;
            }
            put_op(&mut cur, tid, avail as u32, client, (flags & !(OP_START | OP_COMMIT)) | was | OP_CONTINUE);
            cur.extend_from_slice(&rest[..avail]);
            n += 1;
            rest = &rest[avail..];
            first = false;
            recs.push((std::mem::take(&mut cur), n));
            n = 0;
        }
    }
    if n > 0 {
        recs.push((cur, n));
    }
    recs
}

fn rup(x: usize, a: usize) -> usize {
    x.div_ceil(a) * a
}

/// The old `write_record`, with the fields that depend on the log's state taken from the real header.
fn old_render(data: &[u8], nops: u32, cycle: u32, blk: u32, tail: u64, prev_blk: u32, uuid: &[u8], log_bb: usize) -> Vec<u8> {
    let len = rup(data.len().max(1), BBS);
    let nblk = len / BBS;
    let lsn = ((cycle as u64) << 32) | blk as u64;
    let mut raw = vec![0u8; (1 + nblk) * BBS];
    raw[BBS..BBS + data.len()].copy_from_slice(data);
    raw[0..4].copy_from_slice(&REC_MAGIC.to_be_bytes());
    raw[4..8].copy_from_slice(&cycle.to_be_bytes());
    raw[8..12].copy_from_slice(&2u32.to_be_bytes());
    raw[12..16].copy_from_slice(&(len as u32).to_be_bytes());
    raw[16..24].copy_from_slice(&lsn.to_be_bytes());
    raw[24..32].copy_from_slice(&tail.to_be_bytes());
    raw[36..40].copy_from_slice(&prev_blk.to_be_bytes());
    raw[40..44].copy_from_slice(&nops.to_be_bytes());
    raw[300..304].copy_from_slice(&FMT_LINUX_LE.to_be_bytes());
    raw[304..320].copy_from_slice(uuid);
    raw[320..324].copy_from_slice(&(ICLOG as u32).to_be_bytes());
    for i in 0..nblk {
        let w = u32::from_be_bytes(raw[BBS + i * BBS..BBS + i * BBS + 4].try_into().unwrap());
        raw[44 + 4 * i..48 + 4 * i].copy_from_slice(&w.to_be_bytes());
        let c = if blk as usize + 1 + i >= log_bb { cycle + 1 } else { cycle };
        raw[BBS + i * BBS..BBS + i * BBS + 4].copy_from_slice(&c.to_be_bytes());
    }
    let mut cov = Vec::with_capacity(HDR_CRC_LEN + len);
    cov.extend_from_slice(&raw[..HDR_CRC_LEN]);
    cov.extend_from_slice(&raw[BBS..]);
    let crc = cksum(&cov, CRC_OFF);
    raw[CRC_OFF..CRC_OFF + 4].copy_from_slice(&crc.to_le_bytes());
    raw
}

// ---- decode ----

struct Rec {
    raw: Vec<u8>,
    data: Vec<u8>, // unstamped, to the end of the last op (the unmount record: 20 bytes, its op header says length 0)
    ops: Vec<(u32, u8, u8, Vec<u8>)>,
}

fn decode(raw: &[u8]) -> Rec {
    let nblk = raw.len() / BBS - 1;
    let nops = u32::from_be_bytes(raw[40..44].try_into().unwrap()) as usize;
    let mut d = raw[BBS..].to_vec();
    for i in 0..nblk {
        d[i * BBS..i * BBS + 4].copy_from_slice(&raw[44 + 4 * i..48 + 4 * i]);
    }
    let mut o = 0;
    let mut ops = Vec::new();
    for _ in 0..nops {
        let tid = u32::from_be_bytes(d[o..o + 4].try_into().unwrap());
        let l = u32::from_be_bytes(d[o + 4..o + 8].try_into().unwrap()) as usize;
        let (c, f) = (d[o + 8], d[o + 9]);
        ops.push((tid, c, f, d[o + 12..o + 12 + l].to_vec()));
        o += 12 + l;
    }
    d.truncate(if ops.len() == 1 && ops[0].2 & OP_UNMOUNT != 0 { 20 } else { o });
    Rec { raw: raw.to_vec(), data: d, ops }
}

/// Check every record of the journal against the oracle (the log is `log_bb` blocks from `log_start`). Returns the number
/// of records, of checkpoints that span several, and of records cut in two by the end of the log.
fn verify(journal: &[Ev], cap: usize, log_start: u64, log_bb: usize) -> (usize, usize, usize) {
    let mut recs: Vec<Rec> = Vec::new();
    let mut wraps = 0;
    for (at, e) in journal.iter().enumerate() {
        if let Ev::W { daddr, data, .. } = e {
            if data.len() >= BBS && data.len() % BBS == 0 && data[0..4] == REC_MAGIC.to_be_bytes() {
                let want = BBS + u32::from_be_bytes(data[12..16].try_into().unwrap()) as usize;
                let mut raw = data.clone();
                if raw.len() < want {
                    // the rest is the next write, at the start of the log
                    assert_eq!(*daddr + (raw.len() / BBS) as u64, log_start + log_bb as u64, "a short record not at the end of the log");
                    let Some(Ev::W { daddr: d2, data: rest, .. }) = journal.get(at + 1) else { panic!("half a record") };
                    assert_eq!(*d2, log_start);
                    raw.extend_from_slice(rest);
                    wraps += 1;
                }
                assert_eq!(raw.len(), want);
                recs.push(decode(&raw));
            }
        }
    }
    assert!(!recs.is_empty(), "no log records written");
    let mut i = 0;
    let (mut nrec, mut multi) = (0, 0);
    while i < recs.len() {
        // one checkpoint: from the record with the START op to the one with the COMMIT op; the unmount record stands alone
        let mut j = i;
        let unmount = recs[i].ops.iter().any(|o| o.2 & OP_UNMOUNT != 0);
        while !unmount && !recs[j].ops.iter().any(|o| o.2 & OP_COMMIT != 0 && o.3.is_empty()) {
            j += 1;
            assert!(j < recs.len(), "checkpoint without a commit record");
        }
        // logical ops: join the fragments
        let mut logical: Vec<(u32, u8, u8, Vec<u8>)> = Vec::new();
        for r in &recs[i..=j] {
            for (tid, c, f, d) in &r.ops {
                if f & OP_WAS_CONT != 0 {
                    logical.last_mut().expect("continuation without a start").3.extend_from_slice(d);
                } else {
                    logical.push((*tid, *c, *f & !(OP_CONTINUE | OP_WAS_CONT), d.clone()));
                }
            }
        }
        let old = if unmount { vec![(recs[i].data.clone(), 1)] } else { old_pack(&logical, cap) };
        assert_eq!(old.len(), j - i + 1, "record count of the checkpoint at record {i}");
        for (k, (d, n)) in old.iter().enumerate() {
            let r = &recs[i + k];
            let (cycle, lsn) = (u32::from_be_bytes(r.raw[4..8].try_into().unwrap()), u64::from_be_bytes(r.raw[16..24].try_into().unwrap()));
            let tail = u64::from_be_bytes(r.raw[24..32].try_into().unwrap());
            let prev = u32::from_be_bytes(r.raw[36..40].try_into().unwrap());
            let want = old_render(d, *n, cycle, lsn as u32, tail, prev, &r.raw[304..320], log_bb);
            assert!(want == r.raw, "record {} of the checkpoint at {i} differs from the old writer (data {} vs {} bytes)", k, d.len(), r.data.len());
        }
        nrec += j - i + 1;
        if j > i {
            multi += 1;
        }
        i = j + 1;
    }
    (nrec, multi, wraps)
}

// ---- workload ----

fn fnv(h: &mut u64, b: &[u8]) {
    for x in b {
        *h = (*h ^ *x as u64).wrapping_mul(0x100_0000_01b3);
    }
}

fn journal_hash(j: &[Ev]) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    for e in j {
        match e {
            Ev::W { daddr, data, pre, fua } => {
                fnv(&mut h, &daddr.to_le_bytes());
                fnv(&mut h, &[*pre as u8, *fua as u8]);
                fnv(&mut h, &(data.len() as u64).to_le_bytes());
                fnv(&mut h, data);
            }
            Ev::F => fnv(&mut h, b"F"),
        }
    }
    h
}

/// `wrap`: start that many blocks before the end of the log. Returns the journal, the log's first block and its length.
fn run(path: &str, iclog: usize, many: usize, wrap: Option<u32>) -> (Vec<Ev>, u64, usize) {
    let f = File::open(path).unwrap();
    let sb = open_sb(&f);
    let mut dev = SimDev::new(f);
    let (start, n) = Log::new(&dev, &sb).map(|l| (l.start, l.blocks)).unwrap();
    if let Some(w) = wrap {
        format_clean_log(&mut dev, &sb, 7, n - w).unwrap();
        dev.journal.clear();
    }
    let mut xl = XLog::open(dev, sb).expect("open log");
    xl.iclog_bytes = iclog;
    let root = xl.sb.rootino;
    let (d9, d5, d3, lnk) = (vec![5u8; 9000], vec![6u8; 5000], vec![1u8; 3000], vec![b'x'; 600]);
    let names: Vec<Vec<u8>> = (0..many).map(|k| format!("many-{k:03}-yyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyy").into_bytes()).collect();
    let mut dio = DataIo::new(&mut xl);
    let d = mkdir(&mut xl, &CFG, root, b"lbd", 0o755, &CR, None, NOW).unwrap();
    let f1 = create_file(&mut xl, &CFG, d, b"f1", 0o644, &CR, None, NOW).unwrap();
    dio.write(&mut xl, f1, 0, &d9).unwrap();
    dio.write(&mut xl, f1, 5 << 20, &d5).unwrap();
    dio.fsync(&mut xl, f1, false).unwrap();
    xattr_set(&mut xl, &CFG, f1, b"user.a", &d3, 0, NOW).unwrap();
    xattr_set(&mut xl, &CFG, f1, b"user.b", b"v", 0, NOW).unwrap();
    setattr(&mut xl, &CFG, f1, &SetAttr { mode: Some(0o600), ..Default::default() }, NOW).unwrap();
    dio.truncate(&mut xl, f1, 4096).unwrap();
    symlink(&mut xl, &CFG, d, b"sl", &lnk, &CR, NOW).unwrap();
    for n in &names {
        create_file(&mut xl, &CFG, d, n, 0o644, &CR, None, NOW).unwrap();
    }
    rename(&mut xl, &CFG, d, b"f1", d, b"f2", 0, NOW).unwrap();
    xl.log_force().unwrap();
    for n in &names {
        if let (i, true) = unlink(&mut xl, &CFG, d, n, NOW).unwrap() {
            release(&mut xl, &CFG, i).unwrap();
        }
    }
    for n in [&b"f2"[..], &b"sl"[..]] {
        if let (i, true) = unlink(&mut xl, &CFG, d, n, NOW).unwrap() {
            release(&mut xl, &CFG, i).unwrap();
        }
    }
    reclaim_unlinked(&mut xl).unwrap();
    xl.ail_push_all().unwrap();
    xl.unmount().unwrap();
    (xl.dev.journal, start, n as usize)
}

#[test]
fn records_equal_the_old_writer() {
    let Some(path) = std::env::var("XFS_SAFE_IMG").ok().map(|p| p.split(':').next().unwrap().to_string()) else {
        eprintln!("SKIP: XFS_SAFE_IMG not set");
        return;
    };
    // (record data bytes, files): one record per checkpoint at 32 KiB for few files, many records for 120 files at 1 KiB
    let mut any_multi = false;
    let mut any_wrap = [false; 2];
    let w = |iclog, many| [3, 12, 60, 61, 150].map(|b| (iclog, many, Some(b)));
    let runs = [(ICLOG, 6), (ICLOG, 120), (4096, 120), (1024, 40), (700, 40), (64, 12)].map(|(i, m)| (i, m, None));
    for (iclog, many, wrap) in runs.into_iter().chain(w(ICLOG, 120)).chain(w(4096, 120)).chain(w(700, 40)) {
        let (j, start, n) = run(&path, iclog, many, wrap);
        let (nrec, multi, wraps) = verify(&j, iclog.clamp(64, ICLOG), start, n);
        any_wrap[(iclog == ICLOG) as usize] |= wraps > 0;
        any_multi |= multi > 0;
        if std::env::var("LOGBYTES_PRINT").is_ok() {
            println!("LOGBYTES iclog={iclog} files={many} wrap={wrap:?} journal={:016x} records={nrec} multi={multi} wraps={wraps}", journal_hash(&j));
        }
    }
    assert!(any_wrap == [true; 2], "no record was cut by the end of the log");
    assert!(any_multi, "no checkpoint spanned several records: the test does not cover the splitting");
}
