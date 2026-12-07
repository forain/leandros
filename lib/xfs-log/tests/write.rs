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
    let ip = xl.inode_mut(ino)?;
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
    for w in &ws[1..ws.len() - 1] {
        assert!(!w.0 && !w.1, "middle records: plain");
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
    xl.buf_get(0, 1, BLFT_SB).unwrap()[108] = b'x';
    xl.log_buf(&mut tp, 0, 108, 1).unwrap();
    xl.trans_commit(tp).unwrap();
    xl.log_force().unwrap();
    xl.buf_get(0, 1, BLFT_SB).unwrap()[0] = 0;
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
