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

/// A buffer used all the time (the AGF of AG 0, the lowest address there is) stays while a stream of others passes through a
/// small cache: the device cannot deliver its sector any more, so reading it again would fail.
fn hot_buffer_case(brk: u32) -> Result<()> {
    let (dev, sb) = setup().unwrap();
    let mut xl = XLog::open(dev, sb.clone()).unwrap();
    xl.wr_break = brk;
    xl.cache_max = 0;
    fn one(xl: &mut XLog<SimDev>, daddr: u64, len: u32, tag: u16) -> Result<()> {
        let mut tp = xl.trans_alloc(512)?;
        let r = xl.buf_get(&mut tp, daddr, len, tag).map(|_| ());
        xl.trans_cancel(tp)?;
        r
    }
    // the inode clusters behind the root's
    let (cl, n, _) = xl.inode_cluster(sb.rootino);
    let mut good = Vec::new();
    for k in 0..2000u64 {
        if one(&mut xl, cl + k * n as u64, n, BLFT_DINO).is_ok() {
            good.push(cl + k * n as u64);
        }
    }
    assert!(good.len() >= 12, "image has too few inode clusters: {}", good.len());
    xl.evict_clean(0);
    xl.cache_max = good.len() / 2;
    let agf = sb.agb_daddr(0, 0) + 1;
    one(&mut xl, agf, 1, BLFT_AGF)?;
    xl.dev.fail_read = Some(agf);
    for _ in 0..4 {
        for &d in &good {
            one(&mut xl, d, n, BLFT_DINO)?;
            one(&mut xl, agf, 1, BLFT_AGF)?;
        }
    }
    Ok(())
}

#[test]
fn a_buffer_in_use_is_not_evicted() {
    if setup().is_none() {
        return;
    }
    hot_buffer_case(0).unwrap();
    assert_eq!(hot_buffer_case(WR_BREAK_EVICTADDR), Err(LogError::Io), "address order evicts the AGF first");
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
fn rmt_block(sb: &Superblock, magic: &[u8; 4], blkno: u64) -> Vec<u8> {
    let mut b = vec![0u8; sb.blocksize as usize];
    b[0..4].copy_from_slice(magic);
    b[40..48].copy_from_slice(&blkno.to_be_bytes());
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
        ("attr remote", 17, Box::new(|sb, d, good| rmt_block(sb, if good { b"XARM" } else { b"XXXX" }, d))),
        ("attr remote address", 17, Box::new(|sb, d, good| rmt_block(sb, b"XARM", if good { d } else { d + 8 }))),
        ("symlink", 9, Box::new(|sb, d, good| rmt_block(sb, if good { b"XSLM" } else { b"XXXX" }, d))),
        ("symlink address", 9, Box::new(|sb, d, good| rmt_block(sb, b"XSLM", if good { d } else { d + 8 }))),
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

// ---- review of lane xfsw1: what a dropped clean transaction leaves, sweeps during a push ----

fn plain_files<D: LogDev>(xl: &XLog<D>) -> Vec<u64> {
    let root = xl.sb.rootino;
    (root + 1..root + 90).filter(|&i| xl.inode_view(i).map_or(false, |ip| ip[0] == b'I' && ip[1] == b'N' && ip[4] == 3 && ip[2] == 0x81 && ip[5] == 2)).collect()
}

/// An inode changed in core by a transaction that failed before `log_inode`: the change must not
/// stay in the cache (a later, unrelated commit of the inode would write it out).
fn unlogged_change(brk: u32, cancel: bool) -> (bool, bool, bool) {
    let (dev, sb) = setup().unwrap();
    let root = sb.rootino;
    let mut xl = XLog::open(dev, sb).unwrap();
    xl.wr_break = brk;
    let before = xl.inode_view(root).unwrap();
    let mut tp = xl.trans_alloc(512).unwrap();
    xl.inode_mut(&mut tp, root).unwrap()[176..200].fill(0xee);
    if cancel {
        xl.trans_cancel(tp).unwrap();
    } else {
        drop(tp);
    }
    let seen_now = xl.inode_view(root).unwrap() == before;
    set_mode(&mut xl, root, 0o755).unwrap();
    let seen_later = xl.inode_view(root).unwrap()[176..] == before[176..];
    (seen_now, seen_later, xl.is_shutdown())
}

#[test]
fn an_unlogged_inode_change_is_undone() {
    if setup().is_none() {
        return;
    }
    assert_eq!(unlogged_change(0, false), (true, true, false), "drop");
    assert_eq!(unlogged_change(0, true), (true, true, false), "cancel");
}

/// Three inodes, the first and the last in one cluster, logged in this order by three checkpoints
/// and pushed home together with a tiny cache.
fn push_case(brk: u32) -> bool {
    let (dev, sb) = setup().unwrap();
    let mut xl = XLog::open(dev, sb).unwrap();
    xl.wr_break = brk;
    let f = plain_files(&xl);
    let cl = |xl: &XLog<SimDev>, i: u64| xl.inode_cluster(i).0;
    let a = f[0];
    let c = *f.iter().find(|&&i| i != a && cl(&xl, i) == cl(&xl, a)).unwrap();
    let b = *f.iter().find(|&&i| cl(&xl, i) != cl(&xl, a)).unwrap();
    for (n, i) in [a, b, c].into_iter().enumerate() {
        set_mode(&mut xl, i, 0o611 + n as u16).unwrap();
        xl.log_force().unwrap();
    }
    xl.evict_clean(0);
    xl.cache_max = 1;
    if xl.ail_push_all().is_err() {
        return false;
    }
    xl.evict_clean(0);
    assert_eq!(xl.cache_len(), 0);
    [a, b, c].into_iter().enumerate().all(|(n, i)| mode_of(&xl, i) == 0o611 + n as u16)
}

#[test]
fn a_cache_sweep_during_the_push_loses_no_inode() {
    if setup().is_none() {
        return;
    }
    assert!(push_case(0), "every inode of the push is home");
}

#[test]
fn a_clean_transaction_with_many_holds_is_handed_back() {
    let Some((dev, sb)) = setup() else { return };
    let mut xl = XLog::open(dev, sb.clone()).unwrap();
    let mut tp = xl.trans_alloc(512).unwrap();
    for k in 0..600u32 {
        xl.buf_get_new(&mut tp, sb.agb_daddr(1, 100 + k), sb.blocksize / 512, BLFT_DIR_DATA).unwrap();
    }
    drop(tp);
    assert!(!xl.is_shutdown(), "a read-only transaction must not shut the filesystem down");
    assert_eq!(xl.leak_stats(), (0, 0, 0));
}

/// `link` into a short-form directory that has to become a block directory, with no free space.
#[test]
fn enospc_in_a_directory_conversion_leaves_the_directory_whole() {
    let Ok(p) = std::env::var("XFS_DIR_IMG") else {
        eprintln!("SKIP: XFS_DIR_IMG not set");
        return;
    };
    let f = File::open(p).unwrap();
    let mut b = vec![0u8; 4096];
    f.read_at(&mut b, 0).unwrap();
    let sb = Superblock::open(&b).unwrap().0;
    let mut xl = XLog::open(SimDev::new(f), sb.clone()).unwrap();
    let now = (1_700_000_000, 5);
    let d = create(&mut xl, sb.rootino, b"w1dir", 0o040755, 0, 0, None, now).unwrap();
    let t = create(&mut xl, sb.rootino, b"w1file", 0o100644, 0, 0, None, now).unwrap();
    let nm = |i: usize| format!("name_{i:04}_xxxxxxxxxx").into_bytes();
    let mut n = 0;
    loop {
        let mut c = Dir::load(&xl, d).unwrap();
        c.add(&xl, DEnt { name: nm(n), ino: t, ftype: 1 }).unwrap();
        if c.form != Form::Sf {
            break;
        }
        link(&mut xl, d, &nm(n), t, now).unwrap();
        n += 1;
    }
    let set_longest = |xl: &mut XLog<SimDev>, v: Option<Vec<u32>>| -> Vec<u32> {
        let mut old = Vec::new();
        let mut tp = xl.trans_alloc(4096).unwrap();
        for ag in 0..sb.agcount {
            let a = sb.agb_daddr(ag, 0) + 1;
            let o: usize = 56 /* agf_longest */;
            let b = xl.buf_get(&mut tp, a, 1, BLFT_AGF).unwrap();
            old.push(u32::from_be_bytes(b[o..o + 4].try_into().unwrap()));
            b[o..o + 4].copy_from_slice(&v.as_ref().map_or(0, |v| v[ag as usize]).to_be_bytes());
            xl.log_buf(&mut tp, a, o, 4).unwrap();
        }
        xl.trans_commit(tp).unwrap();
        old
    };
    let old = set_longest(&mut xl, None);
    let before = readdir(&xl, d).unwrap();
    assert_eq!(link(&mut xl, d, &nm(n), t, now), Err(LogError::NoSpace));
    assert!(!xl.is_shutdown());
    assert_eq!(readdir(&xl, d).expect("the directory is still readable"), before);
    set_longest(&mut xl, Some(old));
    link(&mut xl, d, &nm(n), t, now).unwrap();
    assert_eq!(readdir(&xl, d).unwrap().len(), n + 1);
    xl.unmount().unwrap();
}

/// `SimDev` with `bytes` written at `off` of the sector run starting at `daddr`, the sector's checksum right (an AG header, a
/// 512-byte inode): the value is what must be refused, not the checksum.
fn patched(daddr: u64, off: usize, bytes: &[u8]) -> (SimDev, Superblock) {
    let (mut dev, sb) = setup().unwrap();
    let d = daddr + (off / 512) as u64;
    let mut sec = [0u8; 512];
    dev.read(d, &mut sec).unwrap();
    sec[off % 512..off % 512 + bytes.len()].copy_from_slice(bytes);
    if sec[..2] == *b"IN" && sb.inodesize == 512 {
        xfs_core::crc::update_cksum(&mut sec, xfs_core::inode::DINODE_CRC_OFF);
    } else if let Some(c) = xfs_log::replay::crc_off(&sec) {
        xfs_core::crc::update_cksum(&mut sec, c);
    }
    dev.ov.insert(d, sec);
    (dev, sb)
}

#[test]
fn a_bad_agfl_index_is_an_error_not_a_panic() {
    let Some((_, sb)) = setup() else { return };
    let agf = sb.agb_daddr(0, 0) + 1;
    let bad = 4000u32.to_be_bytes();
    let (dev, sb) = patched(agf, 40 /* agf_flfirst */, &bad);
    let mut xl = XLog::open(dev, sb).unwrap();
    let mut tp = xl.trans_alloc(65536).unwrap();
    assert!(xl.try_lock_ag(&mut tp, 0));
    let n: usize = 48 /* agf_flcount */;
    // a long list makes the fixup take blocks off it
    let b = xl.buf_get(&mut tp, agf, 1, BLFT_AGF).unwrap();
    b[n..n + 4].copy_from_slice(&100u32.to_be_bytes());
    let r = Alloc::new(&mut xl, &mut tp).agfl_fix(0);
    assert!(matches!(r, Err(LogError::Corrupt(_))), "{r:?}");
}

#[test]
fn a_wrapping_extent_count_or_fork_offset_is_an_error_not_a_panic() {
    let Some((dev, sb)) = setup() else { return };
    let xl = XLog::open(dev, sb).unwrap();
    let ino = plain_files(&xl)[0];
    let (daddr, _, off) = xl.inode_cluster(ino);
    let nr64 = u64::from_be_bytes(xl.inode_view(ino).unwrap()[120..128].try_into().unwrap()) & xfs_core::inode::DIFLAG2_NREXT64 != 0;
    if nr64 {
        let (dev, sb) = patched(daddr, off as usize + 24, &(1u64 << 60).to_be_bytes());
        let xl = XLog::open(dev, sb).unwrap();
        assert!(matches!(load_ro(&xl, ino), Err(LogError::Corrupt(_))));
    }
    let (dev, sb) = patched(daddr, off as usize + 82, &[255]);
    let xl = XLog::open(dev, sb).unwrap();
    assert!(matches!(load_ro(&xl, ino), Err(LogError::Corrupt(_))));
}

#[test]
fn negative_control_unlogged_change_stays_without_the_undo() {
    if setup().is_none() {
        return;
    }
    assert_eq!(unlogged_change(WR_BREAK_NORESTORE, false), (false, false, false));
}

#[test]
fn negative_control_sweeping_during_the_push_loses_an_inode() {
    if setup().is_none() {
        return;
    }
    assert!(!push_case(WR_BREAK_PUSHSWEEP));
}

/// The undo must not bring back what another transaction has replaced by a commit.
#[test]
fn giving_up_does_not_revert_another_transactions_commit() {
    let Some((dev, sb)) = setup() else { return };
    let root = sb.rootino;
    let mut xl = XLog::open(dev, sb).unwrap();
    let mut a = xl.trans_alloc(512).unwrap();
    xl.inode_mut(&mut a, root).unwrap();
    set_mode(&mut xl, root, 0o711).unwrap();
    drop(a);
    set_mode(&mut xl, root + 1, 0o600).unwrap();
    assert_eq!(mode_of(&xl, root), 0o711);
    assert!(!xl.is_shutdown());
}

#[test]
fn negative_control_dirty_drop_without_the_shutdown_goes_unnoticed() {
    let Some((dev, sb)) = setup() else { return };
    let root = sb.rootino;
    let mut xl = XLog::open(dev, sb).unwrap();
    xl.wr_break = WR_BREAK_DIRTYDROP;
    let mut tp = xl.trans_alloc(512).unwrap();
    xl.inode_mut(&mut tp, root).unwrap()[2] ^= 1;
    xl.log_inode(&mut tp, root).unwrap();
    drop(tp);
    assert!(!xl.is_shutdown() && xl.trans_alloc(512).is_ok());
}

#[test]
fn negative_control_without_the_hand_back_a_drop_on_another_thread_leaks() {
    let Some((dev, sb)) = setup() else { return };
    let mut xl = XLog::open(dev, sb).unwrap();
    xl.wr_break = WR_BREAK_NOHANDBACK;
    let mut tp = xl.trans_alloc(512).unwrap();
    assert!(xl.try_lock_ag(&mut tp, 1));
    std::thread::spawn(move || drop(tp)).join().unwrap();
    assert_ne!(xl.leak_stats(), (0, 0, 0));
    let mut tp = xl.trans_alloc(512).unwrap();
    assert!(!xl.try_lock_ag(&mut tp, 1));
}

#[test]
fn a_failed_read_in_a_clean_transaction_does_not_shut_down() {
    let Some((mut dev, sb)) = setup() else { return };
    let bad = sb.agb_daddr(1, 100);
    dev.fail_read = Some(bad);
    let mut xl = XLog::open(dev, sb.clone()).unwrap();
    let mut tp = xl.trans_alloc(512).unwrap();
    assert!(matches!(xl.buf_get(&mut tp, bad, 8, BLFT_DIR_DATA), Err(LogError::Io)));
    drop(tp);
    assert!(!xl.is_shutdown());
    assert!(set_mode(&mut xl, sb.rootino, 0o755).is_ok());
}

/// A block freed and taken again by one transaction is logged whole: seen here as a reservation of
/// three sectors that one 4 KiB image overruns.
#[test]
fn a_block_freed_and_reused_in_one_transaction_is_logged_whole() {
    let Some((dev, sb)) = setup() else { return };
    let d = sb.agb_daddr(1, 100);
    let mut xl = XLog::open(dev, sb).unwrap();
    let mut tp = xl.trans_alloc(512).unwrap();
    xl.buf_get_new(&mut tp, d, 8, BLFT_DIR_DATA).unwrap()[0] = 1;
    xl.log_buf(&mut tp, d, 0, 1).unwrap();
    xl.buf_inval(&mut tp, d, 8, BLFT_DIR_DATA).unwrap();
    xl.buf_get_new(&mut tp, d, 8, BLFT_DIR_DATA).unwrap();
    assert!(matches!(xl.trans_commit(tp), Err(LogError::Shutdown("transaction exceeded its log reservation"))));
}

/// A leaf-form data block whose last 8 bytes are neither an entry nor free space (valid CRC).
#[test]
fn a_directory_block_with_a_bad_last_slot_is_an_error_not_a_panic() {
    let Ok(p) = std::env::var("XFS_DIR_IMG") else {
        eprintln!("SKIP: XFS_DIR_IMG not set");
        return;
    };
    let f = File::open(p).unwrap();
    let mut b = vec![0u8; 4096];
    f.read_at(&mut b, 0).unwrap();
    let sb = Superblock::open(&b).unwrap().0;
    let mut xl = XLog::open(SimDev::new(f), sb.clone()).unwrap();
    let now = (1_700_000_000, 5);
    let d = create(&mut xl, sb.rootino, b"w1leaf", 0o040755, 0, 0, None, now).unwrap();
    let t = create(&mut xl, sb.rootino, b"w1leaff", 0o100644, 0, 0, None, now).unwrap();
    let mut n = 0;
    while Dir::load(&xl, d).unwrap().form != Form::Leaf {
        link(&mut xl, d, format!("name_{n:04}_xxxxxxxxxx").as_bytes(), t, now).unwrap();
        n += 1;
    }
    xl.log_force().unwrap();
    xl.ail_push_all().unwrap();
    xl.evict_clean(0);
    let (fk, _) = load_ro(&xl, d).unwrap();
    let bs = sb.blocksize as usize;
    let size = u64::from_be_bytes(xl.inode_view(d).unwrap()[56..64].try_into().unwrap());
    let last = size / bs as u64 - 1;
    let daddr = sb.fsb_daddr(fk.lookup(last).unwrap().fsb);
    let mut b = vec![0u8; bs];
    xl.dev.read(daddr, &mut b).unwrap();
    // shorten the free region at the end of the block by 8 bytes
    let o = u16::from_be_bytes([b[bs - 2], b[bs - 1]]) as usize;
    assert_eq!(b[o..o + 2], [0xff, 0xff]);
    let l = u16::from_be_bytes([b[o + 2], b[o + 3]]) - 8;
    b[o + 2..o + 4].copy_from_slice(&l.to_be_bytes());
    b[bs - 10..bs - 8].copy_from_slice(&(o as u16).to_be_bytes());
    b[bs - 8..].fill(0);
    xfs_core::crc::update_cksum(&mut b, 4);
    for (i, c) in b.chunks(512).enumerate() {
        xl.dev.ov.insert(daddr + i as u64, c.try_into().unwrap());
    }
    assert!(matches!(Dir::load(&xl, d).map(|_| ()), Err(LogError::Corrupt("dir: data entry"))));
}

/// Freeing a chunk drops its inodes' committed changes from the CIL at its own commit, not before: a
/// log force in the middle of the transaction writes them (they belong to finished transactions).
#[test]
fn a_freed_inodes_committed_change_stays_in_the_log_until_the_free_commits() {
    let Some((dev, sb)) = setup() else { return };
    let mut xl = XLog::open(dev, sb.clone()).unwrap();
    let ino = plain_files(&xl)[0];
    for force in [true, false] {
        set_mode(&mut xl, ino, 0o640).unwrap();
        assert_eq!((xl.cil_len(), xl.ail_len()), (1, 0));
        let mut tp = xl.trans_alloc(4096).unwrap();
        xl.inode_mut(&mut tp, sb.rootino).unwrap();
        xl.log_inode(&mut tp, sb.rootino).unwrap();
        xl.inode_forget(&mut tp, ino);
        if force {
            xl.log_force().unwrap();
            assert_eq!((xl.cil_len(), xl.ail_len()), (0, 1), "the finished transaction is in the checkpoint");
        }
        xl.trans_commit(tp).unwrap();
        assert_eq!(xl.cil_len(), 1, "only the root inode is left to log");
        xl.log_force().unwrap();
        xl.ail_push_all().unwrap();
        assert_eq!((xl.ail_len(), xl.leak_stats()), (0, (0, 0, 0)));
    }
}
