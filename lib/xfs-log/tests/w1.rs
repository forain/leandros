//! Lane xfsw1 (kernel wiring of the writer): shared state and `Send`, clean transactions that
//! return an error cancel, dirty ones shut the log down, the cache is bounded by evicting clean
//! entries, `verify_home` covers AGI, directory, attribute and symlink blocks, and hostile
//! on-disk data returns an error instead of panicking. Needs XFS_TEST_IMG like tests/write.rs;
//! nothing is written to the image (SimDev keeps writes in memory).
//! Each behaviour has a negative control: a `wr_break` bit (or, for `Send`, the type itself) that
//! brings back the old behaviour and makes the test fail.
use std::fs::File;
use std::os::unix::fs::FileExt;
use std::sync::Arc;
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

fn set_mode<D: LogDev>(xl: &mut XLog<D>, ino: u64, perm: u16) -> Result<()> {
    let mut tp = xl.trans_alloc(512)?;
    let ip = xl.inode_mut(&mut tp, ino)?;
    let m = u16::from_be_bytes([ip[2], ip[3]]);
    ip[2..4].copy_from_slice(&((m & 0o170000) | perm).to_be_bytes());
    xl.log_inode(&mut tp, ino)?;
    xl.trans_commit(tp)
}

fn mode_of<D: LogDev>(xl: &XLog<D>, ino: u64) -> u16 {
    u16::from_be_bytes([xl.inode_view(ino).unwrap()[2], xl.inode_view(ino).unwrap()[3]]) & 0o7777
}

fn assert_send<T: Send>() {}
fn assert_send_sync<T: Send + Sync>() {}

#[test]
fn log_txn_and_state_are_send() {
    // compile-time: with `Rc<Cell<bool>>` in the log this does not build
    assert_send::<XLog<SimDev>>();
    assert_send::<Txn>();
    assert_send_sync::<LogState>();
    assert_send_sync::<Arc<LogState>>();
}

#[test]
fn state_handle_reads_shutdown_without_the_log() {
    let Some((mut dev, sb)) = setup() else { return };
    dev.fail_write = Some(0);
    let mut xl = XLog::open(dev, sb.clone()).unwrap();
    let st = xl.state();
    let t = std::thread::spawn({
        let st = st.clone();
        move || st.is_shutdown()
    });
    assert!(!t.join().unwrap());
    set_mode(&mut xl, sb.rootino, 0o700).unwrap();
    assert!(xl.log_force().is_err());
    let st2 = st.clone();
    assert!(std::thread::spawn(move || st2.is_shutdown()).join().unwrap());
}

/// A clean transaction (a reservation, an AG lock, a read-only hold) that goes away on an error
/// hands everything back and does not shut the log down.
fn clean_drop_case(brk: u32) -> (bool, (u64, usize, usize), bool) {
    let (dev, sb) = setup().unwrap();
    let root = sb.rootino;
    let mut xl = XLog::open(dev, sb).unwrap();
    xl.wr_break = brk;
    {
        let mut tp = xl.trans_alloc(512).unwrap();
        assert!(xl.try_lock_ag(&mut tp, 0));
        let _ = xl.inode_mut(&mut tp, root).unwrap(); // held, not logged
        // an error return: the transaction is just dropped
    }
    let stats = xl.leak_stats();
    let down = xl.is_shutdown();
    let works = set_mode(&mut xl, root, 0o755).is_ok();
    (down, stats, works)
}

#[test]
fn clean_transaction_dropped_cancels_quietly() {
    if setup().is_none() {
        return;
    }
    let (down, stats, works) = clean_drop_case(0);
    assert!(!down, "a clean drop must not shut the log down");
    assert_eq!(stats, (0, 0, 0), "reservation, AG lock and hold are handed back");
    assert!(works);
}

#[test]
fn negative_control_old_drop_poisons() {
    if setup().is_none() {
        return;
    }
    let (down, _, works) = clean_drop_case(WR_BREAK_CLEANDROP);
    assert!(down && !works, "with the old behaviour the clean drop shuts the log down");
}

#[test]
fn clean_transaction_dropped_on_another_thread() {
    let Some((dev, sb)) = setup() else { return };
    let mut xl = XLog::open(dev, sb.clone()).unwrap();
    let mut tp = xl.trans_alloc(512).unwrap();
    assert!(xl.try_lock_ag(&mut tp, 1));
    std::thread::spawn(move || drop(tp)).join().unwrap();
    assert_eq!(xl.leak_stats(), (0, 0, 0));
    let mut tp = xl.trans_alloc(512).unwrap();
    assert!(xl.try_lock_ag(&mut tp, 1), "the lock was handed back");
    xl.trans_cancel(tp).unwrap();
    assert!(!xl.is_shutdown());
}

#[test]
fn dirty_transaction_dropped_shuts_down() {
    let Some((dev, sb)) = setup() else { return };
    let root = sb.rootino;
    let mut xl = XLog::open(dev, sb).unwrap();
    {
        let mut tp = xl.trans_alloc(512).unwrap();
        let ip = xl.inode_mut(&mut tp, root).unwrap();
        ip[2] ^= 1;
        xl.log_inode(&mut tp, root).unwrap();
        // an error return after the change: never half applied
    }
    assert!(xl.is_shutdown());
    assert!(matches!(xl.trans_alloc(512), Err(LogError::Shutdown(_))));
    assert!(matches!(xl.log_force(), Err(LogError::Shutdown(_))));
}

#[test]
fn dirty_transaction_cancelled_shuts_down_and_clean_one_does_not() {
    let Some((dev, sb)) = setup() else { return };
    let root = sb.rootino;
    let mut xl = XLog::open(dev, sb).unwrap();
    let tp = xl.trans_alloc(512).unwrap();
    xl.trans_cancel(tp).unwrap();
    assert!(!xl.is_shutdown());
    let mut tp = xl.trans_alloc(512).unwrap();
    xl.inode_mut(&mut tp, root).unwrap();
    xl.log_inode(&mut tp, root).unwrap();
    assert!(matches!(xl.trans_cancel(tp), Err(LogError::Shutdown(_))));
}

/// Touch many inodes with a tiny cache limit: the cache stays bounded, and what is read back is
/// right whether it came from the cache or from the device.
fn evict_case(brk: u32) -> (usize, bool) {
    let (dev, sb) = setup().unwrap();
    let root = sb.rootino;
    let mut xl = XLog::open(dev, sb.clone()).unwrap();
    xl.wr_break = brk;
    xl.cache_max = 8;
    let inos: Vec<u64> = (root + 1..root + 90)
        .filter(|&i| xl.inode_view(i).map_or(false, |ip| ip[0] == b'I' && ip[1] == b'N' && ip[4] == 3 && ip[2] == 0x81 && ip[5] == 2))
        .collect();
    assert!(inos.len() >= 20, "image has too few plain files");
    let mut peak = 0;
    for (n, &i) in inos.iter().enumerate() {
        set_mode(&mut xl, i, 0o600 + (n as u16 % 64)).unwrap();
        xl.log_force().unwrap();
        xl.ail_push_all().unwrap();
        peak = peak.max(xl.cache_len());
    }
    let ok = inos.iter().enumerate().all(|(n, &i)| mode_of(&xl, i) == 0o600 + (n as u16 % 64));
    (peak, ok)
}

#[test]
fn clean_entries_are_evicted_and_the_cache_is_bounded() {
    if setup().is_none() {
        return;
    }
    let (peak, ok) = evict_case(0);
    assert!(peak <= 10, "cache grew to {peak} entries with cache_max 8");
    assert!(ok, "values read after eviction are right");
}

#[test]
fn negative_control_without_eviction_the_cache_grows() {
    if setup().is_none() {
        return;
    }
    let (peak, _) = evict_case(WR_BREAK_NOEVICT);
    assert!(peak > 10, "without eviction the cache holds everything it read ({peak})");
}

#[test]
fn dirty_entries_are_never_evicted() {
    let Some((dev, sb)) = setup() else { return };
    let root = sb.rootino;
    let mut xl = XLog::open(dev, sb).unwrap();
    xl.cache_max = 2;
    let inos: Vec<u64> = (root + 1..root + 90)
        .filter(|&i| xl.inode_view(i).map_or(false, |ip| ip[0] == b'I' && ip[1] == b'N' && ip[4] == 3 && ip[2] == 0x81 && ip[5] == 2))
        .take(12)
        .collect();
    // committed (in the CIL), never forced: the device does not have these changes
    for (n, &i) in inos.iter().enumerate() {
        set_mode(&mut xl, i, 0o640 + n as u16).unwrap();
    }
    for (n, &i) in inos.iter().enumerate() {
        assert_eq!(mode_of(&xl, i), 0o640 + n as u16, "a dirty inode must stay cached");
    }
    xl.log_force().unwrap(); // now in the AIL, not home
    for _ in 0..4 {
        xl.evict_clean(0);
    }
    for (n, &i) in inos.iter().enumerate() {
        assert_eq!(mode_of(&xl, i), 0o640 + n as u16, "an inode in the AIL must stay cached");
    }
    xl.ail_push_all().unwrap();
    xl.evict_clean(0);
    assert_eq!(xl.cache_len(), 0, "everything is clean and home now");
    for (n, &i) in inos.iter().enumerate() {
        assert_eq!(mode_of(&xl, i), 0o640 + n as u16);
    }
}

/// Push a buffer of `tag` with `data` (made in core at a spare address) home.
fn push_buf(tag: u16, brk: u32, mk: impl Fn(&Superblock, u64) -> Vec<u8>, at: Option<u64>) -> Result<()> {
    let (dev, sb) = setup().unwrap();
    let mut xl = XLog::open(dev, sb.clone()).unwrap();
    xl.wr_break = brk;
    let daddr = at.unwrap_or_else(|| sb.agb_daddr(sb.agcount - 1, 40));
    let data = mk(&sb, daddr);
    let len_bb = (data.len() / 512) as u32;
    let mut tp = xl.trans_alloc(512)?;
    xl.buf_init(&mut tp, daddr, len_bb, tag, data)?;
    xl.trans_commit(tp)?;
    xl.log_force()?;
    xl.ail_push_all()
}

fn dir_block(sb: &Superblock, daddr: u64, magic: &[u8; 4], blkno: u64) -> Vec<u8> {
    let _ = daddr;
    let mut b = vec![0u8; sb.blocksize as usize];
    b[0..4].copy_from_slice(magic);
    b[8..16].copy_from_slice(&blkno.to_be_bytes());
    b
}
fn leaf_block(sb: &Superblock, magic: u16, blkno: u64) -> Vec<u8> {
    let mut b = vec![0u8; sb.blocksize as usize];
    b[8..10].copy_from_slice(&magic.to_be_bytes());
    b[16..24].copy_from_slice(&blkno.to_be_bytes());
    b
}
fn rmt_block(sb: &Superblock, magic: &[u8; 4]) -> Vec<u8> {
    let mut b = vec![0u8; sb.blocksize as usize];
    b[0..4].copy_from_slice(magic);
    b
}

type Case = (&'static str, u16, Box<dyn Fn(&Superblock, u64, bool) -> Vec<u8>>);

fn cases() -> Vec<Case> {
    vec![
        ("dir data", 11, Box::new(|sb, d, good| dir_block(sb, d, b"XDD3", if good { d } else { d + 1 }))),
        ("dir block", 10, Box::new(|sb, d, good| dir_block(sb, d, b"XDB3", if good { d } else { d + 1 }))),
        ("dir free", 12, Box::new(|sb, d, good| dir_block(sb, d, b"XDF3", if good { d } else { d + 1 }))),
        ("dir leaf1", 13, Box::new(|sb, d, good| leaf_block(sb, 0x3df1, if good { d } else { d + 1 }))),
        ("attr leaf", 16, Box::new(|sb, d, good| leaf_block(sb, 0x3bee, if good { d } else { d + 1 }))),
        ("attr remote", 17, Box::new(|sb, _, good| rmt_block(sb, if good { b"XARM" } else { b"XXXX" }))),
        ("symlink", 9, Box::new(|sb, _, good| rmt_block(sb, if good { b"XSLM" } else { b"XXXX" }))),
    ]
}

#[test]
fn verify_home_accepts_good_dir_attr_symlink_blocks() {
    if setup().is_none() {
        return;
    }
    for (name, tag, mk) in cases() {
        let r = push_buf(tag, 0, |sb, d| mk(sb, d, true), None);
        assert!(r.is_ok(), "{name}: a good block is written home ({r:?})");
    }
}

#[test]
fn verify_home_refuses_bad_dir_attr_symlink_blocks() {
    if setup().is_none() {
        return;
    }
    for (name, tag, mk) in cases() {
        let r = push_buf(tag, 0, |sb, d| mk(sb, d, false), None);
        assert!(matches!(r, Err(LogError::Shutdown(_))), "{name}: a bad block must shut the log down, got {r:?}");
    }
}

#[test]
fn negative_control_unchecked_home_writes_accept_bad_blocks() {
    if setup().is_none() {
        return;
    }
    for (name, tag, mk) in cases() {
        let r = push_buf(tag, WR_BREAK_NOVERIFY, |sb, d| mk(sb, d, false), None);
        assert!(r.is_ok(), "{name}: the old verifier lets it through ({r:?})");
    }
}

fn agi_case(brk: u32, bad: u8) -> Result<()> {
    let (dev, sb) = setup().unwrap();
    let mut xl = XLog::open(dev, sb.clone()).unwrap();
    xl.wr_break = brk;
    let agi = sb.agb_daddr(0, 0) + 2;
    let mut tp = xl.trans_alloc(512)?;
    let b = xl.buf_get(&mut tp, agi, 1, BLFT_AGI)?;
    match bad {
        1 => b[4..8].copy_from_slice(&7u32.to_be_bytes()),  // version
        2 => b[8..12].copy_from_slice(&1u32.to_be_bytes()), // an AG number that is not this sector's
        _ => {}
    }
    xl.log_buf(&mut tp, agi, 0, 16)?;
    xl.trans_commit(tp)?;
    xl.log_force()?;
    xl.ail_push_all()
}

#[test]
fn verify_home_checks_the_agi() {
    if setup().is_none() {
        return;
    }
    assert!(agi_case(0, 0).is_ok());
    assert!(matches!(agi_case(0, 1), Err(LogError::Shutdown(_))), "bad AGI version");
    assert!(matches!(agi_case(0, 2), Err(LogError::Shutdown(_))), "AGI of another AG");
    // negative control
    assert!(agi_case(WR_BREAK_NOVERIFY, 1).is_ok());
    assert!(agi_case(WR_BREAK_NOVERIFY, 2).is_ok());
}

// ---- panic audit: on-disk data that does not fit returns an error ----

#[test]
fn inode_with_forkoff_beyond_the_inode_is_an_error_not_a_panic() {
    let Some((mut dev, sb)) = setup() else { return };
    let root = sb.rootino;
    let xl = XLog::open(SimDev::new(File::open(std::env::var("XFS_TEST_IMG").unwrap()).unwrap()), sb.clone()).unwrap();
    // find an inode and corrupt di_forkoff (offset 82) in the device overlay
    let (daddr, _len, off) = xl.inode_cluster(root + 1);
    let mut sec = [0u8; 512];
    xl.dev.read(daddr + off as u64 / 512, &mut sec).unwrap();
    sec[(off as usize % 512) + 82] = 255;
    dev.ov.insert(daddr + off as u64 / 512, sec);
    drop(xl);
    let mut xl = XLog::open(dev, sb).unwrap();
    let mut tp = xl.trans_alloc(512).unwrap();
    let r = xl.inode_mut(&mut tp, root + 1).map(|_| ());
    assert!(matches!(r, Err(LogError::Corrupt(_))), "{r:?}");
    // the transaction is clean: dropping it does not shut the log down
    drop(tp);
    assert!(!xl.is_shutdown());
}

#[test]
fn an_inode_whose_extent_count_does_not_fit_fails_the_commit_instead_of_panicking() {
    let Some((dev, sb)) = setup() else { return };
    let root = sb.rootino;
    let mut xl = XLog::open(dev, sb.clone()).unwrap();
    let ino = (root + 1..root + 90).find(|&i| xl.inode_view(i).map_or(false, |ip| ip[0] == b'I' && ip[4] == 3 && ip[2] == 0x81 && ip[5] == 2)).unwrap();
    let mut tp = xl.trans_alloc(512).unwrap();
    let ip = xl.inode_mut(&mut tp, ino).unwrap();
    // nextents far beyond the fork (the field depends on the large-extent-count flag)
    if u64::from_be_bytes(ip[120..128].try_into().unwrap()) & xfs_core::inode::DIFLAG2_NREXT64 != 0 {
        ip[24..32].copy_from_slice(&50_000u64.to_be_bytes());
    } else {
        ip[76..80].copy_from_slice(&50_000u32.to_be_bytes());
    }
    xl.log_inode_fork(&mut tp, ino).unwrap();
    let r = xl.trans_commit(tp);
    assert!(matches!(r, Err(LogError::Shutdown(_))), "{r:?}");
    assert!(xl.is_shutdown());
}
