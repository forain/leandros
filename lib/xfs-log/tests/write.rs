//! Log writer tests on the real xs image's geometry. Nothing is written to the image: the
//! simulated device keeps the writes in memory. Needs XFS_TEST_IMG (tests/xfs/xfstrans-test.sh
//! sets it); skips loudly otherwise. The Linux side of the proof is the crash matrix script.
use std::fs::File;
use std::os::unix::fs::FileExt;
use xfs_core::inode::Dinode;
use xfs_core::sb::Superblock;
use xfs_log::*;

mod common;
use common::sim::*;

fn setup() -> Option<(SimDev, Superblock)> {
    let p = match std::env::var("XFS_TEST_IMG") {
        Ok(p) => p,
        Err(_) => {
            eprintln!("SKIP: XFS_TEST_IMG not set (run tests/xfs/xfstrans-test.sh)");
            return None;
        }
    };
    let f = File::open(p).unwrap();
    let mut b = vec![0u8; 4096];
    f.read_at(&mut b, 0).unwrap();
    let sb = Superblock::open(&b).unwrap().0;
    Some((SimDev::new(f), sb))
}

const ROOT: u64 = 0; // replaced by the sb's root inode

fn set_mode<D: LogDev>(xl: &mut XLog<D>, ino: u64, perm: u16) -> Result<()> {
    let mut tp = xl.trans_alloc(512)?;
    let ip = xl.inode_mut(&mut tp, ino)?;
    let m = u16::from_be_bytes([ip[2], ip[3]]);
    ip[2..4].copy_from_slice(&((m & 0o170000) | perm).to_be_bytes());
    xl.log_inode(&mut tp, ino)?;
    xl.trans_commit(tp)
}

fn disk_mode<D: BlockDev>(dev: &D, rec: &Recovered, sb: &Superblock, ino: u64) -> u16 {
    let (ag, bno, off) = xfs_core::inode::inode_location(sb, ino);
    let daddr = sb.agb_daddr(ag, bno) + off as u64 / 512;
    let mut s = vec![0u8; 512];
    rec.read(dev, daddr, &mut s).unwrap();
    let o = off % 512;
    Dinode::parse(sb, ino, &{
        let mut full = vec![0u8; sb.inodesize as usize];
        for i in 0..full.len() / 512 {
            rec.read(dev, daddr + i as u64, &mut full[i * 512..(i + 1) * 512]).unwrap();
        }
        let _ = o;
        full
    })
    .unwrap()
    .mode
        & 0o7777
}

#[test]
fn commit_force_replays_in_memory() {
    let Some((dev, sb)) = setup() else { return };
    let root = sb.rootino;
    let _ = ROOT;
    let mut xl = XLog::open(dev, sb.clone()).unwrap();
    set_mode(&mut xl, root, 0o751).unwrap();
    set_mode(&mut xl, root, 0o752).unwrap(); // second change of the same item: one copy in the CIL
    assert_eq!(xl.cil_len(), 1);
    xl.log_force().unwrap();
    assert_eq!((xl.cil_len(), xl.ail_len()), (0, 1));
    let rec = recover(&xl.dev, &sb).unwrap();
    assert!(!rec.clean);
    assert_eq!(rec.stats.transactions, 1);
    assert_eq!(disk_mode(&xl.dev, &rec, &sb, root), 0o752);
}

#[test]
fn flush_fua_ordering_of_a_checkpoint() {
    let Some((dev, sb)) = setup() else { return };
    let mut xl = XLog::open(dev, sb.clone()).unwrap();
    xl.iclog_bytes = 128; // several records per checkpoint
    for i in 0..6u16 {
        set_mode(&mut xl, sb.rootino, 0o700 + i).unwrap();
    }
    xl.log_force().unwrap();
    let ws: Vec<(bool, bool)> = xl.dev.journal.iter().filter_map(|e| if let Ev::W { pre, fua, .. } = e { Some((*pre, *fua)) } else { None }).collect();
    assert!(ws.len() >= 2, "expected a multi-record checkpoint, got {}", ws.len());
    assert!(ws[0].0 && !ws[0].1, "first record: PREFLUSH only");
    for (i, w) in ws.iter().enumerate().skip(1).take(ws.len() - 2) {
        assert!(!w.1, "middle records are never FUA");
        assert_eq!(w.0, i % 8 == 0, "middle records flush only every 8th");
    }
    assert!(ws[ws.len() - 1].0 && ws[ws.len() - 1].1, "commit record: PREFLUSH|FUA");
    // home writes only after the commit, and the flush that covers them before the tail moves
    xl.ail_push_all().unwrap();
    let last_log = xl.dev.journal.len();
    assert!(matches!(xl.dev.journal[last_log - 1], Ev::F));
    let tail_before = xl.tail();
    set_mode(&mut xl, sb.rootino, 0o600).unwrap();
    xl.log_force().unwrap();
    assert!(xl.tail() >= tail_before);
}

#[test]
fn io_error_shuts_down_and_writes_nothing_more() {
    let Some((mut dev, sb)) = setup() else { return };
    dev.fail_write = Some(0);
    let mut xl = XLog::open(dev, sb.clone()).unwrap();
    set_mode(&mut xl, sb.rootino, 0o700).unwrap();
    assert_eq!(xl.log_force(), Err(LogError::Io));
    assert!(xl.is_shutdown());
    assert!(matches!(xl.trans_alloc(16), Err(LogError::Shutdown(_))));
    assert!(matches!(xl.ail_push_all(), Err(LogError::Shutdown(_))));
    assert!(xl.dev.journal.is_empty(), "no write may follow a failed one");
}

#[test]
fn corrupt_buffer_is_never_written_home() {
    let Some((dev, sb)) = setup() else { return };
    let mut xl = XLog::open(dev, sb.clone()).unwrap();
    // log the superblock buffer, then break its magic in the cache before it goes home
    let mut tp = xl.trans_alloc(512).unwrap();
    xl.buf_get(&mut tp, 0, 1, BLFT_SB).unwrap()[108] = b'x';
    xl.log_buf(&mut tp, 0, 108, 1).unwrap();
    xl.trans_commit(tp).unwrap();
    xl.log_force().unwrap();
    // an in-core change nobody logged (held by a transaction that never logs it, then cancelled)
    let mut tp2 = xl.trans_alloc(512).unwrap();
    xl.buf_get(&mut tp2, 0, 1, BLFT_SB).unwrap()[0] = 0;
    xl.trans_cancel(tp2).unwrap();
    assert!(matches!(xl.ail_push_all(), Err(LogError::Shutdown(_))));
    let home = xl.dev.journal.iter().filter(|e| matches!(e, Ev::W { daddr, .. } if *daddr == 0)).count();
    assert_eq!(home, 0, "a buffer that failed verification must not be written");
    // the log written before the shutdown still recovers
    let rec = recover(&xl.dev, &sb).unwrap();
    assert_eq!(rec.stats.transactions, 1);
}

#[test]
fn log_full_when_reservation_cannot_fit() {
    let Some((dev, sb)) = setup() else { return };
    let mut xl = XLog::open(dev, sb).unwrap();
    xl.space_limit_bb = 40;
    assert_eq!(xl.trans_alloc(200_000).err(), Some(LogError::LogFull));
    assert!(!xl.is_shutdown());
}

#[test]
fn torn_commit_record_is_not_replayed() {
    let Some((dev, sb)) = setup() else { return };
    let mut xl = XLog::open(dev, sb.clone()).unwrap();
    set_mode(&mut xl, sb.rootino, 0o711).unwrap();
    xl.log_force().unwrap();
    let before = xl.head();
    set_mode(&mut xl, sb.rootino, 0o722).unwrap();
    xl.log_force().unwrap();
    // tear the second record: its data sector never reached the disk
    let log = Log::new(&xl.dev, &sb).unwrap();
    let data_sector = log.start + before.blk as u64 + 1;
    xl.dev.ov.insert(data_sector, [0u8; 512]);
    let rec = recover(&xl.dev, &sb).unwrap();
    assert_eq!(rec.stats.transactions, 1);
    assert_eq!(disk_mode(&xl.dev, &rec, &sb, sb.rootino), 0o711);
}

#[test]
fn unmount_leaves_a_clean_log_and_cover_drains() {
    let Some((dev, sb)) = setup() else { return };
    let mut xl = XLog::open(dev, sb.clone()).unwrap();
    set_mode(&mut xl, sb.rootino, 0o755).unwrap();
    xl.cover().unwrap();
    assert_eq!((xl.cil_len(), xl.ail_len()), (0, 0));
    assert_eq!(xl.stats.covers, 1);
    xl.unmount().unwrap();
    let log = Log::new(&xl.dev, &sb).unwrap();
    let loc = log.locate().unwrap();
    assert!(loc.unmounted && loc.is_clean());
    assert!(xl.trans_alloc(16).is_err());
    // a log that ended in an unmount record opens again; a dirty one is refused
    let mut dirty = XLog::open(SimDev::new(File::open(std::env::var("XFS_TEST_IMG").unwrap()).unwrap()), sb.clone()).unwrap();
    set_mode(&mut dirty, sb.rootino, 0o700).unwrap();
    dirty.log_force().unwrap();
    assert!(XLog::open(dirty.dev, sb).is_err());
}

#[test]
fn wrapped_log_stamps_cycles_and_replays() {
    let Some((mut dev, sb)) = setup() else { return };
    let n = Log::new(&dev, &sb).unwrap().blocks;
    format_clean_log(&mut dev, &sb, 9, n - 3).unwrap();
    let mut xl = XLog::open(dev, sb.clone()).unwrap();
    assert_eq!(xl.head(), Pos { cycle: 9, blk: n - 1 });
    set_mode(&mut xl, sb.rootino, 0o744).unwrap();
    xl.log_force().unwrap(); // header at the last block, data wraps to cycle 10
    assert_eq!(xl.head().cycle, 10);
    let rec = recover(&xl.dev, &sb).unwrap();
    assert_eq!(rec.stats.transactions, 1);
    assert_eq!(disk_mode(&xl.dev, &rec, &sb, sb.rootino), 0o744);
}

fn sector<D: BlockDev>(dev: &D, rec: &Recovered, daddr: u64) -> Vec<u8> {
    let mut b = vec![0u8; 512];
    rec.read(dev, daddr, &mut b).unwrap();
    b
}

fn agf_put<D: LogDev>(xl: &mut XLog<D>, off: usize, v: [u8; 8]) -> Result<()> {
    let mut tp = xl.trans_alloc(512)?;
    xl.buf_get(&mut tp, 1, 1, BLFT_AGF)?[off..off + 8].copy_from_slice(&v);
    xl.log_buf(&mut tp, 1, off, 8)?;
    xl.trans_commit(tp)
}

#[test]
fn relog_carries_chunks_that_are_not_home_yet() {
    // M1: chunk 0 of the AGF changes in checkpoint 1, chunk 1 in 2 and 3; an AIL push in between
    // moves the tail past checkpoint 1 while the AGF is pinned in the CIL and not home.
    let Some((dev, sb)) = setup() else { return };
    let mut xl = XLog::open(dev, sb.clone()).unwrap();
    agf_put(&mut xl, 100, [1; 8]).unwrap();
    xl.log_force().unwrap();
    set_mode(&mut xl, sb.rootino, 0o640).unwrap();
    agf_put(&mut xl, 132, [2; 8]).unwrap();
    xl.log_force().unwrap();
    agf_put(&mut xl, 132, [3; 8]).unwrap();
    xl.ail_push_all().unwrap(); // the root inode goes home, the AGF (in the CIL) does not
    xl.log_force().unwrap();
    assert!(xl.tail() > Pos { cycle: 1, blk: 0 });
    let rec = recover(&xl.dev, &sb).unwrap();
    // replay from the moved tail: checkpoint 1 is behind it, so checkpoints 2/3 must carry chunk 0
    let agf = sector(&xl.dev, &rec, 1);
    assert_eq!(&agf[100..108], &[1; 8], "chunk 0 lost: relog dropped a chunk that was not home");
    assert_eq!(&agf[132..140], &[3; 8]);
}

#[test]
fn open_transaction_items_are_not_written_home() {
    // M2: an AIL push (explicit and from trans_alloc pass 0) must not write an item that a
    // running transaction has modified in core.
    let Some((dev, sb)) = setup() else { return };
    let root = sb.rootino;
    let mut xl = XLog::open(dev, sb.clone()).unwrap();
    set_mode(&mut xl, root, 0o644).unwrap();
    xl.log_force().unwrap();
    let (daddr, _, _) = xl.inode_cluster(root);
    let homes = |xl: &XLog<SimDev>| xl.dev.journal.iter().filter(|e| matches!(e, Ev::W { daddr: d, .. } if *d == daddr)).count();
    let mut tp = xl.trans_alloc(512).unwrap();
    let ip = xl.inode_mut(&mut tp, root).unwrap();
    ip[2..4].copy_from_slice(&0o777u16.to_be_bytes());
    xl.log_inode(&mut tp, root).unwrap();
    xl.ail_push_all().unwrap();
    assert_eq!(homes(&xl), 0, "explicit push wrote an uncommitted inode");
    let lim = xl.space_limit_bb;
    xl.space_limit_bb = 9;
    assert_eq!(xl.trans_alloc(1024).err(), Some(LogError::LogFull));
    xl.space_limit_bb = lim;
    assert_eq!(homes(&xl), 0, "trans_alloc pass 0 wrote an uncommitted inode");
    xl.trans_commit(tp).unwrap();
    xl.log_force().unwrap();
    xl.ail_push_all().unwrap();
    assert_eq!(homes(&xl), 1, "after the commit the push writes it");
}

#[test]
fn long_checkpoints_flush_every_eighth_record() {
    // M3: no more than 8 records of a checkpoint can be unflushed at once.
    let Some((dev, sb)) = setup() else { return };
    let mut xl = XLog::open(dev, sb.clone()).unwrap();
    xl.iclog_bytes = 64;
    for i in 0..6u64 {
        let mut tp = xl.trans_alloc(512).unwrap();
        let ino = sb.rootino + i;
        if let Ok(ip) = xl.inode_mut(&mut tp, ino) {
            ip[2..4].copy_from_slice(&0o700u16.to_be_bytes());
            xl.log_inode(&mut tp, ino).unwrap();
        }
        xl.trans_commit(tp).unwrap();
    }
    xl.log_force().unwrap();
    let ws: Vec<(bool, bool)> = xl.dev.journal.iter().filter_map(|e| if let Ev::W { pre, fua, .. } = e { Some((*pre, *fua)) } else { None }).collect();
    assert!(ws.len() >= 20, "want a checkpoint of 20+ records, got {}", ws.len());
    for (i, w) in ws.iter().enumerate() {
        let last = i == ws.len() - 1;
        assert_eq!(w.0, i == 0 || last || i % 8 == 0, "record {} preflush", i);
        assert_eq!(w.1, last, "record {} fua", i);
    }
}

#[test]
fn unmount_syncs_the_lazy_counters() {
    // S8: the superblock counters are brought in line with the AG headers at unmount.
    let Some((mut dev, sb)) = setup() else { return };
    let mut s0 = [0u8; 512];
    dev.read(0, &mut s0).unwrap();
    let want = u64::from_be_bytes(s0[128..136].try_into().unwrap());
    let mut bad = s0;
    bad[128..136].copy_from_slice(&(want + 7).to_be_bytes());
    xfs_core::crc::update_cksum(&mut bad, 224);
    dev.ov.insert(0, bad);
    let mut xl = XLog::open(dev, sb.clone()).unwrap();
    xl.unmount().unwrap();
    let rec = recover(&xl.dev, &sb).unwrap();
    assert!(rec.clean);
    let mut now = [0u8; 512];
    xl.dev.read(0, &mut now).unwrap();
    assert_eq!(u64::from_be_bytes(now[128..136].try_into().unwrap()), want, "icount not synced");
}

/// Replay every journal write but the ones `skip` rejects into a fresh device over the same base.
fn rebuild(base: &File, journal: &[Ev], skip: &dyn Fn(usize, u64, &[u8]) -> Option<(u64, Vec<u8>)>) -> SimDev {
    let mut d = SimDev::new(base.try_clone().unwrap());
    for (i, e) in journal.iter().enumerate() {
        if let Ev::W { daddr, data, .. } = e {
            match skip(i, *daddr, data) {
                Some((a, v)) => {
                    if !v.is_empty() {
                        d.write(a, &v, false, false).unwrap();
                    }
                }
                None => d.write(*daddr, data, false, false).unwrap(),
            }
        }
    }
    d
}

#[test]
fn stale_record_of_the_previous_lap_does_not_hide_a_hole() {
    // S1: a physically wrapped log; a middle record of the newest lap never landed and its blocks
    // still hold a valid record of the previous lap with the same length.
    let Some((mut dev, sb)) = setup() else { return };
    let n = Log::new(&dev, &sb).unwrap().blocks;
    let base = File::open(std::env::var("XFS_TEST_IMG").unwrap()).unwrap();
    format_clean_log(&mut dev, &sb, 3, 100).unwrap();
    let mut xl = XLog::open(dev, sb.clone()).unwrap();
    xl.dev.journal.clear();
    let mut i = 0u16;
    // every checkpoint is one 2-block record, so the records of two laps line up block for block
    let mut bump = |xl: &mut XLog<SimDev>| {
        set_mode(xl, sb.rootino, 0o700 + i).unwrap();
        i = (i + 1) % 8;
        xl.log_force().unwrap();
    };
    while xl.head().cycle == 3 {
        bump(&mut xl);
    }
    assert_eq!(xl.head().blk, 0, "laps must line up");
    while xl.head().blk < 144 {
        bump(&mut xl);
    }
    let cycle = xl.head().cycle;
    // journal index of the first record of the new lap (block 0), then one write per record
    let log_start = Log::new(&xl.dev, &sb).unwrap().start;
    let first = xl.dev.journal.iter().rposition(|e| matches!(e, Ev::W { daddr, .. } if *daddr == log_start)).unwrap();
    let mut prefix = SimDev::new(base.try_clone().unwrap());
    for e in &xl.dev.journal[..first] {
        if let Ev::W { daddr, data, .. } = e {
            prefix.write(*daddr, data, false, false).unwrap();
        }
    }
    // Variants: the log ends after record `end` of the new lap and record `hole` never landed,
    // while the blocks of `hole` (block 2 * hole >= 104) hold the valid previous-lap record.
    // Where the cycle bisection happens to probe the hole it finds it by itself; where it does
    // not, only the predecessor check of the prev-chain walk does.
    let mut checked = 0;
    for end in 54..=70usize {
        for hole in (end - 7).max(52)..end {
            let mut d = SimDev::new(base.try_clone().unwrap());
            d.ov = prefix.ov.clone();
            for (j, e) in xl.dev.journal[first..=first + end].iter().enumerate() {
                if let (Ev::W { daddr, data, .. }, true) = (e, j != hole) {
                    d.write(*daddr, data, false, false).unwrap();
                }
            }
            let loc = Log::new(&d, &sb).unwrap().locate().unwrap();
            assert_eq!(loc.head, Pos { cycle, blk: 2 * hole as u32 }, "end {} hole {}: head must stop before the hole", end, hole);
            recover(&d, &sb).unwrap_or_else(|e| panic!("end {} hole {}: {:?}", end, hole, e));
            checked += 1;
        }
    }
    assert!(checked > 80);
    let _ = n;
}

#[test]
fn torn_head_that_overwrote_the_old_tail() {
    // S2: the head laps the tail; the newest record is torn (its header sector never landed)
    // and its blocks overwrote the old tail record that the previous record points to.
    let Some((dev, sb)) = setup() else { return };
    let base = File::open(std::env::var("XFS_TEST_IMG").unwrap()).unwrap();
    let root = sb.rootino;
    let mut xl = XLog::open(dev, sb.clone()).unwrap();
    xl.unmount_reserve = false;
    // an inode of an early checkpoint stays held by an open transaction: the tail cannot move
    let other = root + 1;
    let mut t0 = xl.trans_alloc(512).unwrap();
    xl.inode_mut(&mut t0, other).unwrap()[2..4].copy_from_slice(&0o755u16.to_be_bytes());
    xl.log_inode(&mut t0, other).unwrap();
    xl.trans_commit(t0).unwrap();
    xl.log_force().unwrap();
    let mut hold = xl.trans_alloc(512).unwrap();
    xl.inode_mut(&mut hold, other).unwrap()[2..4].copy_from_slice(&0o700u16.to_be_bytes());
    xl.log_inode(&mut hold, other).unwrap();
    let tail0 = xl.tail();
    let mut i = 0u16;
    loop {
        match xl.trans_alloc(512) {
            Ok(mut tp) => {
                let ip = xl.inode_mut(&mut tp, root).unwrap();
                ip[2..4].copy_from_slice(&(0o600 + (i % 8)).to_be_bytes());
                i += 1;
                xl.log_inode(&mut tp, root).unwrap();
                xl.trans_commit(tp).unwrap();
                xl.log_force().unwrap();
            }
            Err(LogError::LogFull) => break,
            Err(e) => panic!("{:?}", e),
        }
    }
    assert_eq!(xl.tail(), tail0, "the held inode pins the tail");
    xl.trans_commit(hold).unwrap();
    xl.log_force().unwrap();
    xl.ail_push_all().unwrap(); // everything home: the tail jumps to the newest record
    assert!(xl.tail() > tail0);
    let jn = xl.dev.journal.len();
    // checkpoints reach over the old tail: many small transactions (each within its reservation)
    // that share the CIL; the record that straddles the old tail position is the one torn below
    for k in 0..400u64 {
        let ino = root + (k % 60);
        let mut tp = xl.trans_alloc(512).unwrap();
        if let Ok(ip) = xl.inode_mut(&mut tp, ino) {
            ip[2..4].copy_from_slice(&(0o700u16 + (k % 8) as u16).to_be_bytes());
            xl.log_inode(&mut tp, ino).unwrap();
        }
        xl.trans_commit(tp).unwrap();
    }
    xl.log_force().unwrap();
    let tail_bb = Log::new(&xl.dev, &sb).unwrap().start + tail0.blk as u64;
    let big = (jn..xl.dev.journal.len())
        .find(|e| matches!(&xl.dev.journal[*e], Ev::W { daddr, data, .. } if *daddr < tail_bb && tail_bb < *daddr + (data.len() / 512) as u64))
        .expect("a record must cover the old tail");
    let dev2 = rebuild(&base, &xl.dev.journal, &|i, d, v| if i == big { Some((d + 1, v[512..].to_vec())) } else { None });
    let rec = recover(&dev2, &sb).expect("recovery must skip the overwritten tail records");
    assert!(rec.stats.transactions >= 1);
}
