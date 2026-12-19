//! Attribute writer tests (lane xfsattr1) on an image made by tests/xfs/attrimg.sh. Nothing is written to the image: the
//! simulated device keeps the writes in memory. Needs XFS_ATTR_IMG (tests/xfs/xfsattr-test.sh sets it); skips loudly
//! otherwise. The Linux side of the proof is the crash matrix script.
use std::fs::File;
use std::os::unix::fs::FileExt;
use xfs_core::sb::Superblock;
use xfs_log::*;

mod common;
use common::sim::*;

const NOW: (i64, u32) = (1_700_000_000, 5);

fn setup() -> Option<(XLog<SimDev>, Vec<u64>, usize)> {
    let p = match std::env::var("XFS_ATTR_IMG") {
        Ok(p) => p,
        Err(_) => {
            eprintln!("SKIP: XFS_ATTR_IMG not set (run tests/xfs/xfsattr-test.sh)");
            return None;
        }
    };
    let f = File::open(p).unwrap();
    let mut b = vec![0u8; 4096];
    f.read_at(&mut b, 0).unwrap();
    let sb = Superblock::open(&b).unwrap().0;
    let bs = sb.blocksize as usize;
    let root = sb.rootino;
    let xl = XLog::open(SimDev::new(f), sb).unwrap();
    // regular files without attributes
    let free: Vec<u64> = (root + 1..root + 90)
        .filter(|&i| {
            xl.inode_view(i).map_or(false, |ip| ip[0] == b'I' && ip[1] == b'N' && ip[4] == 3 && ip[2] == 0x81 && ip[5] == 2) && attr_load(&xl, i).map_or(false, |c| c.form == AForm::None)
        })
        .collect();
    assert!(free.len() >= 4, "not enough clean files in the image");
    Some((xl, free, bs))
}

fn val(n: usize, s: u8) -> Vec<u8> {
    (0..n).map(|i| s.wrapping_add((i * 13 + i / 7) as u8)).collect()
}

#[test]
fn forms_convert_both_ways() {
    let Some((mut xl, f, bs)) = setup() else { return };
    let ino = f[0];
    attr_set(&mut xl, ino, NS_USER, b"a", b"1", SetMode::Any, NOW).unwrap();
    assert_eq!(attr_load(&xl, ino).unwrap().form, AForm::Sf);
    attr_set(&mut xl, ino, NS_ROOT, b"t", &val(200, 1), SetMode::Create, NOW).unwrap();
    attr_set(&mut xl, ino, NS_SECURE, b"s", b"", SetMode::Any, NOW).unwrap();
    assert_eq!(attr_load(&xl, ino).unwrap().form, AForm::Sf);
    // a value over 255 bytes forces the leaf
    let big = val(300, 2);
    attr_set(&mut xl, ino, NS_USER, b"big", &big, SetMode::Any, NOW).unwrap();
    let c = attr_load(&xl, ino).unwrap();
    assert_eq!(c.form, AForm::Leaf);
    assert_eq!(c.ents.len(), 4);
    // a remote value, the biggest one allowed
    let rem = val(65536, 3);
    attr_set(&mut xl, ino, NS_USER, b"rem", &rem, SetMode::Any, NOW).unwrap();
    let c = attr_load(&xl, ino).unwrap();
    assert!(c.ents.iter().any(|e| e.name == b"rem" && e.is_remote()));
    assert_eq!(attr_get(&xl, ino, NS_USER, b"rem").unwrap().unwrap(), rem);
    assert_eq!(attr_get(&xl, ino, NS_USER, b"big").unwrap().unwrap(), big);
    assert_eq!(attr_get(&xl, ino, NS_SECURE, b"s").unwrap().unwrap(), b"");
    assert_eq!(attr_get(&xl, ino, NS_ROOT, b"a").unwrap(), None);
    // replace the remote value by a smaller remote one, then by a local one
    attr_set(&mut xl, ino, NS_USER, b"rem", &val(bs * 3, 4), SetMode::Replace, NOW).unwrap();
    assert_eq!(attr_get(&xl, ino, NS_USER, b"rem").unwrap().unwrap(), val(bs * 3, 4));
    attr_set(&mut xl, ino, NS_USER, b"rem", b"tiny", SetMode::Replace, NOW).unwrap();
    // removal brings it back to the short form once the 300 byte value goes
    attr_remove(&mut xl, ino, NS_USER, b"big", NOW).unwrap();
    assert_eq!(attr_load(&xl, ino).unwrap().form, AForm::Sf);
    for (ns, n) in [(NS_USER, &b"a"[..]), (NS_ROOT, b"t"), (NS_SECURE, b"s"), (NS_USER, b"rem")] {
        attr_remove(&mut xl, ino, ns, n, NOW).unwrap();
    }
    let c = attr_load(&xl, ino).unwrap();
    assert_eq!((c.form, c.ents.len(), c.exts.len()), (AForm::None, 0, 0));
    let ip = xl.inode_view(ino).unwrap();
    assert_eq!(u64::from_be_bytes(ip[64..72].try_into().unwrap()), 0, "di_nblocks after the fork is gone");
    xl.unmount().unwrap();
}

#[test]
fn mode_errors() {
    let Some((mut xl, f, _)) = setup() else { return };
    let ino = f[1];
    assert_eq!(attr_remove(&mut xl, ino, NS_USER, b"x", NOW), Err(LogError::NotFound));
    assert_eq!(attr_set(&mut xl, ino, NS_USER, b"x", b"1", SetMode::Replace, NOW), Err(LogError::NotFound));
    attr_set(&mut xl, ino, NS_USER, b"x", b"1", SetMode::Create, NOW).unwrap();
    assert_eq!(attr_set(&mut xl, ino, NS_USER, b"x", b"2", SetMode::Create, NOW), Err(LogError::Exists));
    // the same name in another namespace is another attribute
    attr_set(&mut xl, ino, NS_ROOT, b"x", b"3", SetMode::Create, NOW).unwrap();
    assert_eq!(attr_get(&xl, ino, NS_USER, b"x").unwrap().unwrap(), b"1");
    assert!(matches!(attr_set(&mut xl, ino, NS_USER, b"", b"1", SetMode::Any, NOW), Err(LogError::Invalid(_))));
    assert!(matches!(attr_set(&mut xl, ino, NS_USER, &[b'n'; 256], b"1", SetMode::Any, NOW), Err(LogError::Invalid(_))));
    assert!(matches!(attr_set(&mut xl, ino, NS_USER, b"v", &vec![0u8; 65537], SetMode::Any, NOW), Err(LogError::Invalid(_))));
    assert!(matches!(attr_set(&mut xl, ino, 0x80, b"v", b"", SetMode::Any, NOW), Err(LogError::Invalid(_))));
}

/// A leaf that would need the da-node form is refused and nothing changes (inode bytes, attributes).
#[test]
fn node_form_is_refused_before_anything_changes() {
    let Some((mut xl, f, _)) = setup() else { return };
    let ino = f[2];
    let mut n = 0;
    let err = loop {
        let before = xl.inode_view(ino).unwrap();
        match attr_set(&mut xl, ino, NS_USER, format!("name_{:05}", n).as_bytes(), &val(40, n as u8), SetMode::Any, NOW) {
            Ok(()) => n += 1,
            Err(e) => {
                assert_eq!(xl.inode_view(ino).unwrap(), before, "a refused set changed the inode");
                break e;
            }
        }
        assert!(n < 2000);
    };
    assert_eq!(err, LogError::Unsupported("attr da-node form"));
    assert_eq!(attr_list(&xl, ino).unwrap().len(), n);
    for i in 0..n {
        assert_eq!(attr_get(&xl, ino, NS_USER, format!("name_{:05}", i).as_bytes()).unwrap().unwrap(), val(40, i as u8));
    }
    xl.unmount().unwrap();
}

/// Attributes next to a data fork that grows: the extent list moves to a btree root in the space the attributes left.
#[test]
fn attributes_and_data_fork_share_the_inode() {
    let Some((mut xl, f, _)) = setup() else { return };
    let ino = f[3];
    attr_set(&mut xl, ino, NS_USER, b"a", &val(100, 9), SetMode::Any, NOW).unwrap();
    for i in 0..40u64 {
        let res = fork_res(&xl, ino, 1 << 17, 4).unwrap();
        let mut tp = xl.trans_alloc(res).unwrap();
        let mut d = Dfops::new();
        let mut fk = load(&mut xl, &mut tp, ino).unwrap();
        let mut a = Alloc::new(&mut xl, &mut tp);
        lock_fork_ags(&mut a, ino, &fk, &[]).unwrap();
        let (added, _) = alloc_range_p(&mut a, &mut d, ino, &mut fk, i * 3, 1, true).unwrap();
        store(&mut a, &mut d, ino, &mut fk, added).unwrap();
        a.finish(&mut d).unwrap();
        drop(a);
        xl.trans_commit(tp).unwrap();
        // the attribute survives every growth, and grows too
        assert_eq!(attr_get(&xl, ino, NS_USER, b"a").unwrap().unwrap(), val(100, 9));
    }
    attr_set(&mut xl, ino, NS_USER, b"b", &val(120, 1), SetMode::Any, NOW).unwrap();
    let (fk, _) = load_ro(&xl, ino).unwrap();
    assert_eq!(fk.exts.len(), 40);
    assert_eq!(attr_list(&xl, ino).unwrap().len(), 2);
    xl.unmount().unwrap();
}
