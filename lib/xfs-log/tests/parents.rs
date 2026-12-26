//! Parent pointers (attr.rs `parent_prep`): every name change on a volume with the feature changes the pointer in the same transaction.
//! Needs XFS_PARENT_IMG, an image with them (tests/xfs/mkimg.sh xs); skips loudly without. Nothing is written to the image: the
//! writes stay in memory, `xfs_repair -n` reads them from a copy (it compares every pointer with the directories).
use std::collections::BTreeSet;
use std::fs::File;
use std::os::unix::fs::FileExt;
use xfs_core::inode::S_IFIFO;
use xfs_core::sb::Superblock;
use xfs_log::ops_ns::*;
use xfs_log::ops_ns::{link, rename, rmdir, unlink};
use xfs_log::*;

mod common;
use common::sim::*;

const CFG: NsCfg = NsCfg { read_only: false };
const CR: Creds = Creds { uid: 0, gid: 0, umask: 0o022 };
const NOW: (i64, u32) = (1_700_000_000, 5);
const PARENT: rwgate::Allow = rwgate::Allow { parent: true, reflink: false };

fn setup() -> Option<(XLog<SimDev>, String)> {
    let Ok(p) = std::env::var("XFS_PARENT_IMG") else {
        eprintln!("SKIP: XFS_PARENT_IMG not set (tests/xfs/mkimg.sh xs)");
        return None;
    };
    let f = File::open(&p).unwrap();
    let mut b = vec![0u8; 4096];
    f.read_at(&mut b, 0).unwrap();
    let sb = Superblock::open(&b).unwrap().0;
    assert!(sb.features_incompat & xfs_core::feature::INCOMPAT_PARENT != 0, "an image without parent pointers");
    Some((XLog::open(SimDev::new(f), sb).unwrap(), p))
}

fn copy(to: &std::path::Path, from: &str) {
    assert!(std::process::Command::new("cp").args(["--sparse=always", "--no-preserve=mode", from]).arg(to).status().unwrap().success());
}

/// Every name below `dir` has its pointer, and there is no other one. Returns how many names.
fn check(xl: &XLog<SimDev>) -> usize {
    let gen = |i: u64| u32::from_be_bytes(xl.inode_view(i).unwrap()[92..96].try_into().unwrap());
    let mut want: std::collections::BTreeMap<u64, BTreeSet<(Vec<u8>, u64, u32)>> = Default::default();
    let mut todo = vec![xl.sb.rootino];
    let mut n = 0;
    while let Some(d) = todo.pop() {
        for e in readdir(xl, d).unwrap() {
            if e.name == b"." || e.name == b".." {
                continue;
            }
            n += 1;
            want.entry(e.ino).or_default().insert((e.name.clone(), d, gen(d)));
            if e.ftype == 2 {
                todo.push(e.ino);
            }
        }
    }
    for (i, w) in &want {
        let l = parents(xl, *i).unwrap();
        let got: BTreeSet<_> = l.iter().map(|(n, p)| (n.clone(), p.ino, p.gen)).collect();
        assert_eq!(l.len(), got.len(), "inode {i}: a pointer twice");
        assert_eq!(&got, w, "inode {i}");
        attr_names(xl, *i, &mut |f, _| Ok(assert!(f & 8 == 0, "a parent pointer is listed"))).unwrap();
    }
    n
}

/// Off by default: every change is refused and nothing happens.
#[test]
fn refused_unless_asked_for() {
    let Some((mut xl, _)) = setup() else { return };
    let (root, before) = (xl.sb.rootino, xl.dev.journal.len());
    assert_eq!(errno(&create_file(&mut xl, &CFG, root, b"new", 0o644, &CR, None, NOW).unwrap_err()), 95);
    assert_eq!(errno(&mkdir(&mut xl, &CFG, root, b"new", 0o755, &CR, None, NOW).unwrap_err()), 95);
    let i = root;
    assert!(matches!(attr_set(&mut xl, i, NS_USER, b"a", b"1", SetMode::Any, NOW), Err(LogError::Unsupported(_))));
    assert_eq!((before, 0), (xl.dev.journal.len(), xl.cil_len()));
}

#[test]
fn every_kind_of_name_change() {
    let Some((mut xl, img)) = setup() else { return };
    xl.parent = true;
    let root = xl.sb.rootino;
    let w = mkdir(&mut xl, &CFG, root, b"w", 0o755, &CR, None, NOW).unwrap();
    let d1 = mkdir(&mut xl, &CFG, w, b"d1", 0o755, &CR, None, NOW).unwrap();
    let d2 = mkdir(&mut xl, &CFG, w, b"d2", 0o755, &CR, None, NOW).unwrap();
    let long = [b'n'; 255];
    let f = create_file(&mut xl, &CFG, d1, &long, 0o644, &CR, None, NOW).unwrap();
    mknod(&mut xl, &CFG, d1, b"p", S_IFIFO | 0o644, (0, 0), &CR, NOW).unwrap();
    mknod(&mut xl, &CFG, d1, &[b'q'; 255], S_IFIFO | 0o644, (0, 0), &CR, NOW).unwrap();
    for (k, l) in [1usize, 40, 100, 290, 296, 300, 336, 337, 1023].into_iter().enumerate() {
        let n = if k % 2 == 0 { format!("s{l}").into_bytes() } else { vec![b'a' + k as u8; 255] };
        let t = vec![b't'; l];
        let i = symlink(&mut xl, &CFG, d1, &n, &t, &CR, NOW).unwrap();
        assert_eq!(readlink(&xl, i).unwrap(), t);
    }
    check(&xl);
    // the same name in two directories: two pointers of one name (and, by the directory in it, not of one hash)
    link(&mut xl, &CFG, d2, &long, f, NOW).unwrap();
    link(&mut xl, &CFG, d2, b"second", f, NOW).unwrap();
    assert_eq!(parents(&xl, f).unwrap().len(), 3);
    check(&xl);
    xattr_set(&mut xl, &CFG, f, b"user.x", &[7; 3000], 0, NOW).unwrap();
    assert_eq!(xattr_list(&xl, f, true).unwrap(), vec![b"user.x".to_vec()]);
    rename(&mut xl, &CFG, d2, b"second", d1, b"third", 0, NOW).unwrap();
    // over another file, and over another name of the same file (nothing happens)
    let g = create_file(&mut xl, &CFG, d1, b"g", 0o644, &CR, None, NOW).unwrap();
    rename(&mut xl, &CFG, d1, b"third", d1, b"g", 0, NOW).unwrap();
    inactivate(&mut xl, g).unwrap();
    rename(&mut xl, &CFG, d1, b"g", d2, &long, 0, NOW).unwrap();
    assert_eq!(parents(&xl, f).unwrap().len(), 3);
    check(&xl);
    // directories, moved and over an empty one
    let s = mkdir(&mut xl, &CFG, d1, b"sub", 0o755, &CR, None, NOW).unwrap();
    for k in 0..30 {
        create_file(&mut xl, &CFG, s, format!("in{k}").as_bytes(), 0o644, &CR, None, NOW).unwrap();
    }
    let e = mkdir(&mut xl, &CFG, d2, b"empty", 0o755, &CR, None, NOW).unwrap();
    rename(&mut xl, &CFG, d1, b"sub", d2, b"empty", 0, NOW).unwrap();
    inactivate(&mut xl, e).unwrap();
    assert_eq!(rename(&mut xl, &CFG, d2, b"empty", d2, &[b'z'; 200], 0, NOW), Ok(()));
    check(&xl);
    // a file without a name gets its first one
    let t = tmpfile(&mut xl, &CFG, d1, 0o600, &CR, NOW).unwrap();
    assert!(parents(&xl, t).unwrap().is_empty());
    link_tmpfile(&mut xl, &CFG, d2, b"was-tmp", t, NOW).unwrap();
    // names that go
    let x = mkdir(&mut xl, &CFG, d2, b"x", 0o755, &CR, None, NOW).unwrap();
    rmdir(&mut xl, &CFG, d2, b"x", NOW).unwrap();
    assert!(parents(&xl, x).unwrap().is_empty());
    inactivate(&mut xl, x).unwrap();
    assert_eq!(unlink(&mut xl, &CFG, d2, &long, NOW).unwrap(), (f, false));
    let n = check(&xl);
    xl.unmount().unwrap();
    repair_clean(&xl, &img, "parents");
    eprintln!("{n} names");
}

/// Hundreds of links to one file: its pointers fill a leaf, then a tree, and go again. Random renames and removals in between.
#[test]
fn many_links_and_random_changes() {
    let Some((mut xl, img)) = setup() else { return };
    xl.parent = true;
    let root = xl.sb.rootino;
    let mut rng = Rng(0x51);
    let dirs: Vec<u64> = (0..4).map(|k| mkdir(&mut xl, &CFG, root, format!("dir{k}").as_bytes(), 0o755, &CR, None, NOW).unwrap()).collect();
    let files: Vec<u64> = (0..3).map(|k| create_file(&mut xl, &CFG, dirs[0], format!("file{k}").as_bytes(), 0o644, &CR, None, NOW).unwrap()).collect();
    let mut names: Vec<(u64, Vec<u8>)> = (0..3).map(|k| (dirs[0], format!("file{k}").into_bytes())).collect();
    let (steps, most) = (2500, 900);
    for k in 0..steps {
        let grow = names.len() < most && k < steps * 2 / 3;
        match rng.below(10) {
            0..=5 if grow => {
                let (d, n) = (dirs[rng.below(4) as usize], format!("{}{k}", "l".repeat(rng.below(40) as usize)).into_bytes());
                let f = files[rng.below(8).min(2) as usize];
                match link(&mut xl, &CFG, d, &n, f, NOW) {
                    Ok(()) => names.push((d, n)),
                    Err(e) => panic!("link {k}: {e:?}"),
                }
            }
            6..=7 => {
                let i = rng.below(names.len() as u64) as usize;
                let (d, n) = (dirs[rng.below(4) as usize], format!("r{}{k}", "x".repeat(rng.below(60) as usize)).into_bytes());
                rename(&mut xl, &CFG, names[i].0, &names[i].1, d, &n, 0, NOW).unwrap();
                names[i] = (d, n);
            }
            _ if names.len() > 1 => {
                let (d, n) = names.swap_remove(rng.below(names.len() as u64) as usize);
                let (i, last) = unlink(&mut xl, &CFG, d, &n, NOW).unwrap();
                if last {
                    inactivate(&mut xl, i).unwrap();
                    // (a file with no name left gets no new one: put another in its place)
                    names.push((d, n.clone()));
                    let new = create_file(&mut xl, &CFG, d, &n, 0o644, &CR, None, NOW).unwrap();
                    assert_eq!(new, i, "the freed inode is not the first free one");
                }
            }
            _ => {}
        }
        if k == steps * 2 / 3 {
            // most of them: Linux's reading of the tree
            let per: Vec<_> = files.iter().map(|&f| parents(&xl, f).unwrap().len()).collect();
            assert!(per[2] > 200 && attr_load(&xl, files[2]).is_err(), "{per:?} pointers: no tree");
            check(&xl);
            xl.unmount().unwrap();
            repair_clean(&xl, &img, "parentmost");
            xl = XLog::open(SimDev { ov: xl.dev.ov, ..SimDev::new(xl.dev.base) }, xl.sb).unwrap();
            xl.parent = true;
        }
        if k % 200 == 0 {
            check(&xl);
            xl.log_force().unwrap();
        }
    }
    check(&xl);
    eprintln!("{} names, pointers per file {:?}", names.len(), files.iter().map(|&f| parents(&xl, f).unwrap().len()).collect::<Vec<_>>());
    xl.unmount().unwrap();
    repair_clean(&xl, &img, "parentlinks");
}

/// One file with 60000 names: its pointers need more than 512 blocks. Then all of the names go, and the file with them.
#[test]
fn a_file_with_60000_names() {
    let Some((mut xl, img)) = setup() else { return };
    xl.parent = true;
    let root = xl.sb.rootino;
    let dir = mkdir(&mut xl, &CFG, root, b"many", 0o755, &CR, None, NOW).unwrap();
    let f = create_file(&mut xl, &CFG, dir, b"n0", 0o644, &CR, None, NOW).unwrap();
    let free = free_blocks(&xl);
    let n = 60_000;
    for k in 1..n {
        link(&mut xl, &CFG, dir, format!("n{k}").as_bytes(), f, NOW).unwrap_or_else(|e| panic!("link {k}: {e:?}"));
    }
    let blocks = u64::from_be_bytes(xl.inode_view(f).unwrap()[64..72].try_into().unwrap());
    assert!(blocks > 512, "{blocks} blocks: not the case to test");
    assert_eq!(check(&xl), n + 1);
    xl.unmount().unwrap();
    repair_clean(&xl, &img, "parent60000");
    let mut xl = XLog::open(SimDev { ov: xl.dev.ov, ..SimDev::new(xl.dev.base) }, xl.sb).unwrap();
    xl.parent = true;
    for k in 0..n {
        let (i, last) = unlink(&mut xl, &CFG, dir, format!("n{k}").as_bytes(), NOW).unwrap();
        assert_eq!((i, last), (f, k + 1 == n));
    }
    inactivate(&mut xl, f).unwrap();
    assert!(free_blocks(&xl) >= free, "blocks lost");
    xl.unmount().unwrap();
    repair_clean(&xl, &img, "parent60000gone");
}

/// Cut the writes of a run of name changes anywhere, recover, and look: no name without its pointer, none the other way round.
/// XFS_PARENT_KEEP=DIR: a copy of some cuts before our recovery, for Linux (tests/xfs/xfsparent-test.sh --linux).
#[test]
fn a_crash_leaves_names_and_pointers_together() {
    let Some((mut xl, img)) = setup() else { return };
    xl.parent = true;
    let root = xl.sb.rootino;
    let mut rng = Rng(0x77);
    let dirs: Vec<u64> = (0..3).map(|k| mkdir(&mut xl, &CFG, root, format!("c{k}").as_bytes(), 0o755, &CR, None, NOW).unwrap()).collect();
    let mut names: Vec<(u64, Vec<u8>)> = Vec::new();
    for k in 0..260u32 {
        let d = dirs[rng.below(3) as usize];
        let n = format!("{}{k}", "n".repeat(rng.below(200) as usize)).into_bytes();
        match rng.below(8) {
            0..=1 => drop(create_file(&mut xl, &CFG, d, &n, 0o644, &CR, None, NOW).unwrap()),
            2 => drop(symlink(&mut xl, &CFG, d, &n, &vec![b't'; 1 + rng.below(600) as usize], &CR, NOW).unwrap()),
            3 => drop(mkdir(&mut xl, &CFG, d, &n, 0o755, &CR, None, NOW).unwrap()),
            4 if !names.is_empty() => {
                let (od, on) = names[rng.below(names.len() as u64) as usize].clone();
                let i = readdir(&xl, od).unwrap().into_iter().find(|e| e.name == on).unwrap();
                if i.ftype != 1 {
                    continue;
                }
                link(&mut xl, &CFG, d, &n, i.ino, NOW).unwrap()
            }
            5..=6 if !names.is_empty() => {
                let i = rng.below(names.len() as u64) as usize;
                rename(&mut xl, &CFG, names[i].0, &names[i].1, d, &n, 0, NOW).unwrap();
                names.remove(i);
            }
            _ if !names.is_empty() => {
                let (od, on) = names.swap_remove(rng.below(names.len() as u64) as usize);
                let e = readdir(&xl, od).unwrap().into_iter().find(|e| e.name == on).unwrap();
                if e.ftype == 2 {
                    rmdir(&mut xl, &CFG, od, &on, NOW).unwrap();
                    inactivate(&mut xl, e.ino).unwrap();
                } else if unlink(&mut xl, &CFG, od, &on, NOW).unwrap().1 {
                    inactivate(&mut xl, e.ino).unwrap();
                }
                continue;
            }
            _ => continue,
        }
        names.push((d, n));
        if k % 7 == 0 {
            xl.log_force().unwrap();
        }
        if k % 60 == 0 {
            xl.ail_push_all().unwrap();
        }
    }
    xl.log_force().unwrap();
    let start = xl.sb.fsb_daddr(xl.sb.logstart);
    let log = (start, start + xl.sb.logblocks as u64 * 8);
    let j = xl.dev.journal;
    let tmp = std::env::temp_dir().join(format!("xfsparent-{}.img", std::process::id()));
    let (mut dirty, mut most) = (0, 0);
    for cut in 0..60u32 {
        let k = if cut == 0 { j.len() } else { rng.below(j.len() as u64 + 1) as usize };
        copy(&tmp, &img);
        crash_image_unit(&File::options().read(true).write(true).open(&tmp).unwrap(), &j, k, cut % 3, &mut rng, log, 8);
        if let (Ok(d), true) = (std::env::var("XFS_PARENT_KEEP"), cut % 5 == 0) {
            copy(&std::path::Path::new(&d).join(format!("cut-{cut}.img")), tmp.to_str().unwrap());
        }
        let dev = SimDev::new(File::open(&tmp).unwrap());
        let mut xl = match recover::plan_with(&dev, &Limits::default(), PARENT).unwrap_or_else(|r| panic!("cut {cut} at {k}: {}", r.message())) {
            Some(p) => {
                dirty += 1;
                p.run(dev).unwrap().0
            }
            None => {
                let sb = rwgate::rw_gate_with(&dev, PARENT).unwrap();
                let mut x = XLog::open(dev, sb).unwrap();
                x.parent = true;
                x
            }
        };
        assert_eq!(rwgate::rw_gate(&xl.dev).unwrap_err().rule, "parent");
        most = most.max(check(&xl));
        xl.unmount().unwrap();
        repair_clean(&xl, tmp.to_str().unwrap(), "parentcut");
    }
    std::fs::remove_file(&tmp).unwrap();
    assert!(dirty > 40 && most > 50, "{dirty} dirty cuts, at most {most} names");
}

/// Volumes that Linux left with an unfinished change of a parent pointer in the log (XFS_PARENT_DIRTY=DIR, made by
/// tests/xfs/xfsparent-test.sh --linux): recovered, the change is there as a whole. The recovery itself is cut and done again.
#[test]
fn what_linux_left_unfinished() {
    let Ok(dir) = std::env::var("XFS_PARENT_DIRTY") else {
        eprintln!("SKIP: XFS_PARENT_DIRTY not set (tests/xfs/xfsparent-test.sh --linux)");
        return;
    };
    let (mut open, mut rng) = ([0; 7], Rng(0x99));
    let tmp = std::env::temp_dir().join(format!("xfsparent-dirty-{}.img", std::process::id()));
    for e in std::fs::read_dir(dir).unwrap() {
        let p = e.unwrap().path();
        let p = p.to_str().unwrap();
        let at = || SimDev::new(File::open(p).unwrap());
        let dev = at();
        let mut b = vec![0u8; 4096];
        dev.read(0, &mut b).unwrap();
        let sb = Superblock::open(&b).unwrap().0;
        for q in &recover_with(&dev, &sb, &Limits::default()).unwrap().pending {
            if q.ty == LI_ATTRI {
                open[q.regions[0][24] as usize] += 1;
            }
        }
        assert_eq!(recover::plan(&dev, &Limits::default()).err().unwrap().rule, "parent");
        let done = |dev: SimDev| -> XLog<SimDev> {
            let plan = recover::plan_with(&dev, &Limits::default(), PARENT).unwrap_or_else(|r| panic!("{p}: {}", r.message()));
            match plan {
                Some(r) => r.run(dev).unwrap_or_else(|e| panic!("{p}: {e:?}")).0,
                None => {
                    let sb = rwgate::rw_gate_with(&dev, PARENT).unwrap();
                    let mut x = XLog::open(dev, sb).unwrap();
                    x.parent = true;
                    x
                }
            }
        };
        let mut xl = done(dev);
        let n = check(&xl);
        xl.unmount().unwrap();
        repair_clean(&xl, p, "parentdirty");
        let log = (sb.fsb_daddr(sb.logstart), sb.fsb_daddr(sb.logstart) + sb.logblocks as u64 * 8);
        for cut in 0..6u32 {
            let k = rng.below(xl.dev.journal.len() as u64 + 1) as usize;
            copy(&tmp, p);
            crash_image_unit(&File::options().read(true).write(true).open(&tmp).unwrap(), &xl.dev.journal, k, cut % 3, &mut rng, log, 8);
            let mut again = done(SimDev::new(File::open(&tmp).unwrap()));
            assert_eq!(check(&again), n, "{p}: recovery cut at {k}");
            again.unmount().unwrap();
            repair_clean(&again, tmp.to_str().unwrap(), "parentdirty2");
            std::fs::remove_file(&tmp).unwrap();
        }
    }
    eprintln!("unfinished changes: {} set, {} removed, {} replaced", open[4], open[5], open[6]);
    assert!(open.iter().sum::<u32>() > 0, "no volume had one");
}
